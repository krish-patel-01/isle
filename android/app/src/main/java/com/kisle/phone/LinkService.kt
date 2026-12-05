// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.BatteryManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.provider.Settings
import android.util.Log
import android.webkit.MimeTypeMap
import android.widget.Toast
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.DataInputStream
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.security.SecureRandom
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/** What a connection's writer sends next. */
private sealed class Out {
    class Message(val bytes: ByteArray) : Out()
    class FileOut(val uri: Uri) : Out()
    object Close : Out()
}

/**
 * Keeps the phone reachable for its laptop while it is paired (or pairing): listens on Protocol.PORT, answers the
 * laptop's probe, and keeps one sealed connection, by which files, links, copies and the battery go either way.
 */
class LinkService : Service() {
    enum class Status { Idle, Pairing, Waiting, Connected }

    companion object {
        const val ACTION_START = "com.kisle.phone.START"
        const val ACTION_PAIR = "com.kisle.phone.PAIR"
        const val ACTION_SEND = "com.kisle.phone.SEND"
        const val ACTION_UNPAIR = "com.kisle.phone.UNPAIR"
        const val EXTRA_SECRET = "secret"
        const val EXTRA_TEXT = "text"
        const val EXTRA_KIND = "kind"

        private const val STATUS_ID = 1
        private const val PAIRING_MS = 10 * 60 * 1000L
        // Each ping wakes the Wi-Fi: no oftener than the laptop's (30 s, gone after 65 s unheard).
        private const val PING_MS = 30_000L
        /** Laptops being greeted at once, at most: a flood of strangers gets no more threads than this. */
        private const val GREETING_AT_ONCE = 4
        private const val SILENT_MS = 65_000

        @Volatile var status = Status.Idle
            private set
        @Volatile var laptopName: String? = null
            private set
        /** The app's screen hears of every change. */
        @Volatile var listener: (() -> Unit)? = null

        fun start(context: Context, intent: Intent = Intent(context, LinkService::class.java).setAction(ACTION_START)) {
            intent.setClass(context, LinkService::class.java)
            context.startForegroundService(intent)
        }

        fun sendText(context: Context, text: String, kind: String) {
            start(context, Intent(ACTION_SEND).putExtra(EXTRA_TEXT, text).putExtra(EXTRA_KIND, kind))
        }
    }

    private val main = Handler(Looper.getMainLooper())
    private val random = SecureRandom()
    private var server: ServerSocket? = null
    private var probes: DatagramSocket? = null
    private var multicast: WifiManager.MulticastLock? = null
    @Volatile private var pairing: ByteArray? = null
    @Volatile private var pairingUntil = 0L
    @Volatile private var session: Session? = null
    @Volatile private var battery: Pair<Int, Boolean>? = null
    private val notes = AtomicInteger(100)
    private val greeting = Semaphore(GREETING_AT_ONCE)

    private val batteryReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1)
            val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, 100)
            if (level < 0 || scale <= 0) return
            val plugged = intent.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) != 0
            val now = (level * 100 / scale) to plugged
            if (now != battery) {
                battery = now
                session?.sendBattery(now)
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel("status", "Connection", NotificationManager.IMPORTANCE_MIN)
                .apply { description = "Whether your laptop is connected" }
        )
        manager.createNotificationChannel(
            NotificationChannel("received", "From your laptop", NotificationManager.IMPORTANCE_DEFAULT)
                .apply { description = "Files and links your laptop sends" }
        )
        manager.createNotificationChannel(
            NotificationChannel("sent", "Sent", NotificationManager.IMPORTANCE_LOW)
                .apply { description = "What reached your laptop" }
        )
        goForeground()
        registerReceiver(batteryReceiver, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        multicast = getSystemService(WifiManager::class.java)?.createMulticastLock("k-isle")?.apply {
            setReferenceCounted(false)
        }
        hearProbes(true)
        listen()
    }

    override fun onDestroy() {
        unregisterReceiver(batteryReceiver)
        multicast?.release()
        session?.close()
        runCatching { server?.close() }
        runCatching { probes?.close() }
        status = Status.Idle
        tell()
        super.onDestroy()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        Log.i("k-isle", "service asked: ${intent?.action}")
        goForeground()
        when (intent?.action) {
            ACTION_PAIR -> {
                pairing = intent.getByteArrayExtra(EXTRA_SECRET)
                pairingUntil = System.currentTimeMillis() + PAIRING_MS
                if (session == null) setStatus(Status.Pairing)
            }
            ACTION_UNPAIR -> {
                session?.send(Protocol.message("unpair"))
                main.postDelayed({ forget() }, 300)
            }
            ACTION_SEND -> send(intent)
            else -> {}
        }
        if (Store.laptop(this) == null && !pairingNow()) {
            if (session == null && intent?.action != ACTION_UNPAIR) stopSelf()
        } else if (session == null && status != Status.Pairing) {
            setStatus(Status.Waiting)
        }
        return START_STICKY
    }

    private fun pairingNow(): Boolean {
        if (pairing != null && System.currentTimeMillis() >= pairingUntil) pairing = null
        return pairing != null
    }

    /**
     * The laptop's probes heard (Wi-Fi lets them through only while asked to, which keeps the phone awake for every
     * packet on the network): only while it is looking for the phone, never once connected.
     */
    private fun hearProbes(on: Boolean) {
        val lock = multicast ?: return
        if (on && !lock.isHeld) lock.acquire()
        if (!on && lock.isHeld) lock.release()
    }

    private fun forget() {
        Store.forget(this)
        session?.close()
        session = null
        laptopName = null
        setStatus(Status.Idle)
        stopSelf()
    }

    // The notification that keeps it running, and says how it is.
    private fun goForeground() {
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE
        )
        val clip = PendingIntent.getActivity(
            this, 1, Intent(this, ClipActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_IMMUTABLE
        )
        val name = laptopName ?: Store.laptop(this)?.name ?: "your laptop"
        val text = when (status) {
            Status.Connected -> "Connected to $name"
            Status.Pairing -> "Waiting for the laptop to pair"
            else -> "Looking for $name on this Wi-Fi or hotspot"
        }
        val builder = Notification.Builder(this, "status")
            .setSmallIcon(R.drawable.ic_island)
            .setContentTitle("K-Isle")
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setShowWhen(false)
        if (status == Status.Connected) {
            builder.addAction(Notification.Action.Builder(null, "Send clipboard", clip).build())
        }
        startForeground(STATUS_ID, builder.build(), ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
    }

    private fun setStatus(now: Status) {
        status = now
        hearProbes(now != Status.Connected)
        main.post {
            goForeground()
            tell()
        }
    }

    private fun tell() {
        main.post { listener?.invoke() }
    }

    private fun toast(text: String) {
        main.post { Toast.makeText(this, text, Toast.LENGTH_SHORT).show() }
    }

    // Listening: the laptop's probes (UDP) and its connection (TCP), each on a thread of its own.
    private fun listen() {
        Thread({
            try {
                val socket = DatagramSocket(null).apply {
                    reuseAddress = true
                    broadcast = true
                    bind(InetSocketAddress(Protocol.PORT))
                }
                probes = socket
                val buffer = ByteArray(512)
                while (!socket.isClosed) {
                    val packet = DatagramPacket(buffer, buffer.size)
                    socket.receive(packet)
                    if (!Protocol.isLocal(packet.address)) continue
                    val probe = runCatching { JSONObject(String(packet.data, 0, packet.length)) }.getOrNull()
                        ?: continue
                    if (probe.optString("k") != Protocol.MAGIC) continue
                    val id = probe.optString("id")
                    val ours = Store.laptop(this)?.id == id || (id == Protocol.PAIR && pairingNow())
                    if (!ours) continue
                    val answer = JSONObject().put("k", Protocol.MAGIC).put("port", Protocol.PORT).toString().toByteArray()
                    socket.send(DatagramPacket(answer, answer.size, packet.address, packet.port))
                }
            } catch (e: Exception) {
                // Closed as the service ends, or the port taken: the laptop still tries the gateway and the last address.
            }
        }, "k-isle-probes").start()
        Thread({
            try {
                val socket = ServerSocket().apply {
                    reuseAddress = true
                    bind(InetSocketAddress(Protocol.PORT))
                }
                server = socket
                while (!socket.isClosed) {
                    val client = socket.accept()
                    if (!Protocol.isLocal(client.inetAddress) || !greeting.tryAcquire()) {
                        runCatching { client.close() }
                        continue
                    }
                    val greeted = AtomicBoolean(false)
                    val done = { if (greeted.compareAndSet(false, true)) greeting.release() }
                    Thread({
                        try { greet(client, done) } finally { done() }
                    }, "k-isle-greet").start()
                }
            } catch (e: Exception) {
            }
        }, "k-isle-listen").start()
    }

    private fun deviceName(): String =
        Settings.Global.getString(contentResolver, Settings.Global.DEVICE_NAME)?.takeIf { it.isNotBlank() }
            ?: Build.MODEL

    /** The laptop's greeting answered: by the paired laptop's secret, or the pairing code's. */
    private fun greet(socket: Socket, greeted: () -> Unit) {
        try {
            socket.soTimeout = 5000
            socket.tcpNoDelay = true
            val input = DataInputStream(BufferedInputStream(socket.getInputStream()))
            val output = BufferedOutputStream(socket.getOutputStream())
            val hello = JSONObject(String(Protocol.readFrame(input, Protocol.MAX_GREETING)))
            if (hello.optString("k") != Protocol.MAGIC || hello.optInt("v") != Protocol.VERSION) {
                socket.close(); return
            }
            val id = hello.optString("id")
            val theirs = Protocol.unb64(hello.optString("n"))?.takeIf { it.size == 16 }
            val laptop = Store.laptop(this)
            val byPairing = id == Protocol.PAIR && pairingNow()
            val secret = when {
                theirs == null -> null
                laptop != null && id == laptop.id -> laptop.secret
                byPairing -> pairing
                else -> null
            }
            if (secret == null || theirs == null) {
                Log.i("k-isle", "refused a laptop asking for ${if (id == Protocol.PAIR) "pairing" else "another phone"}")
                socket.close(); return
            }
            val ours = ByteArray(16).also(random::nextBytes)
            Protocol.writeFrame(output, JSONObject().put("n", Protocol.b64(ours)).toString().toByteArray())
            val (send, receive) = Protocol.keys(secret, theirs, ours)
            val hi = receive.open(Protocol.readFrame(input, Protocol.MAX_GREETING))?.let { JSONObject(String(it)) }
            if (hi?.optString("t") != "hi") {
                Log.w("k-isle", "the laptop's greeting didn't open: another secret")
                socket.close(); return
            }
            val name = Protocol.safeLabel(hi.optString("name"), "Laptop")
            Protocol.writeFrame(output, send.seal(Protocol.message("hi", "name" to deviceName())))
            if (byPairing) {
                val paired = receive.open(Protocol.readFrame(input, Protocol.MAX_GREETING))?.let { JSONObject(String(it)) }
                val newId = paired?.optString("id")
                val newSecret = paired?.optString("secret")?.let(Protocol::unb64)
                if (paired?.optString("t") != "paired" || newId.isNullOrEmpty() || newSecret?.size != 32) {
                    socket.close(); return
                }
                Store.pair(this, Laptop(newId, name, newSecret))
                pairing = null
            } else if (laptop?.name != name) {
                Store.rename(this, name)
            }
            socket.soTimeout = SILENT_MS
            greeted()
            session?.close()
            val started = Session(socket, input, output, send, receive)
            session = started
            laptopName = name
            setStatus(Status.Connected)
            if (byPairing) toast("Paired with $name")
            started.run()
        } catch (e: Exception) {
            Log.w("k-isle", "connection ended: $e")
            runCatching { socket.close() }
        }
    }

    /** What the share sheet, the tile or the app asks to send. */
    private fun send(intent: Intent) {
        val current = session
        if (current == null) {
            toast("${Store.laptop(this)?.name ?: "Your laptop"} isn’t connected")
            return
        }
        intent.getStringExtra(EXTRA_TEXT)?.let { text ->
            val kind = intent.getStringExtra(EXTRA_KIND) ?: "text"
            when {
                text.length > Protocol.MAX_TEXT -> toast("Too long to send")
                kind == "link" -> current.send(Protocol.message("link", "url" to text.trim()))
                else -> current.send(Protocol.message(kind, "text" to text))
            }
            return
        }
        val uris = mutableListOf<Uri>()
        intent.clipData?.let { clip -> for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let(uris::add) }
        for (uri in uris) current.sendFile(uri)
    }

    private fun notify(channel: String, title: String, text: String, open: PendingIntent?) {
        val builder = Notification.Builder(this, channel)
            .setSmallIcon(R.drawable.ic_island)
            .setContentTitle(title)
            .setContentText(text)
            .setAutoCancel(true)
        if (open != null) builder.setContentIntent(open)
        if (channel == "sent") builder.setTimeoutAfter(5000)
        getSystemService(NotificationManager::class.java).notify(notes.incrementAndGet(), builder.build())
    }

    private fun openLink(url: String): PendingIntent = PendingIntent.getActivity(
        this, notes.get() + 1, Intent(Intent.ACTION_VIEW, Uri.parse(url)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        PendingIntent.FLAG_IMMUTABLE
    )

    /** One connection with the laptop: a writer thread with its queue, and this thread reading. */
    private inner class Session(
        private val socket: Socket,
        private val input: DataInputStream,
        private val output: OutputStream,
        private val sendWay: Way,
        private val receiveWay: Way,
    ) {
        private val queue = LinkedBlockingQueue<Out>()
        private val nextId = AtomicInteger(1)
        private val sending = mutableMapOf<Int, String>()
        @Volatile private var closed = false

        fun send(bytes: ByteArray) {
            queue.put(Out.Message(bytes))
        }

        fun sendFile(uri: Uri) {
            queue.put(Out.FileOut(uri))
        }

        fun sendBattery(now: Pair<Int, Boolean>) {
            send(Protocol.message("battery", "level" to now.first, "charging" to now.second))
        }

        fun close() {
            if (closed) return
            closed = true
            queue.put(Out.Close)
            runCatching { socket.close() }
        }

        private fun write(plain: ByteArray) {
            synchronized(output) { Protocol.writeFrame(output, sendWay.seal(plain)) }
        }

        fun run() {
            val writer = Thread({ writeLoop() }, "k-isle-write")
            writer.start()
            battery?.let(::sendBattery)
            try {
                readLoop()
            } catch (e: Exception) {
            } finally {
                close()
                if (session === this) {
                    session = null
                    laptopName = null
                    setStatus(if (Store.laptop(this@LinkService) != null) Status.Waiting else Status.Idle)
                }
            }
        }

        private fun writeLoop() {
            try {
                while (!closed) {
                    when (val out = queue.poll(PING_MS, TimeUnit.MILLISECONDS)) {
                        null -> write(Protocol.message("ping"))
                        is Out.Message -> write(out.bytes)
                        is Out.FileOut -> writeFile(out.uri)
                        Out.Close -> return
                    }
                }
            } catch (e: Exception) {
                close()
            }
        }

        private fun writeFile(uri: Uri) {
            var name = "file"
            var size = -1L
            var temp: File? = null
            // Opened before a byte is written: a file that can't be read is skipped, the link kept.
            val opened: InputStream? = try {
                contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE), null, null, null)
                    ?.use { cursor ->
                        if (cursor.moveToFirst()) {
                            cursor.getString(0)?.let { name = it }
                            if (!cursor.isNull(1)) size = cursor.getLong(1)
                        }
                    }
                // Size unknown: copied first, to say it.
                if (size < 0) {
                    val copy = File.createTempFile("send", null, cacheDir)
                    temp = copy
                    contentResolver.openInputStream(uri)?.use { from -> copy.outputStream().use { from.copyTo(it) } }
                    size = copy.length()
                    copy.inputStream()
                } else {
                    contentResolver.openInputStream(uri)
                }
            } catch (e: Exception) {
                Log.w("k-isle", "couldn't read $uri: $e")
                null
            }
            try {
                val stream: InputStream = opened ?: return toast("Couldn’t read $name")
                if (size > Protocol.MAX_FILE) return toast("$name is too big")
                val id = nextId.getAndIncrement()
                write(Protocol.message("file", "id" to id, "name" to name, "size" to size))
                val buffer = ByteArray(Protocol.CHUNK)
                var sent = 0L
                stream.use {
                    while (true) {
                        val read = it.read(buffer)
                        if (read <= 0) break
                        sent += read
                        write(Protocol.piece(id, buffer, read))
                    }
                }
                if (sent != size) {
                    write(Protocol.message("cancel", "id" to id))
                    toast("Couldn’t send $name")
                    return
                }
                synchronized(sending) { sending[id] = name }
                write(Protocol.message("end", "id" to id))
            } finally {
                temp?.delete()
            }
        }

        // A file coming from the laptop.
        private var comingId = -1
        private var comingName = ""
        private var comingSize = 0L
        private var comingCame = 0L
        private var comingFile: File? = null
        private var comingOut: FileOutputStream? = null

        private fun dropComing() {
            runCatching { comingOut?.close() }
            comingFile?.delete()
            comingOut = null
            comingFile = null
            comingId = -1
        }

        private fun readLoop() {
            while (!closed) {
                val plain = receiveWay.open(Protocol.readFrame(input)) ?: return
                if (plain.isNotEmpty() && plain[0] == Protocol.PIECE && plain.size >= 5) {
                    val id = java.nio.ByteBuffer.wrap(plain, 1, 4).int
                    if (id != comingId) continue
                    comingCame += plain.size - 5
                    if (comingCame > comingSize) {
                        dropComing(); continue
                    }
                    comingOut?.write(plain, 5, plain.size - 5)
                    continue
                }
                val message = runCatching { JSONObject(String(plain)) }.getOrNull() ?: continue
                when (message.optString("t")) {
                    "clip" -> received(message.optString("text"), clip = true)
                    "link" -> received(message.optString("url"), clip = false)
                    "file" -> {
                        dropComing()
                        val size = message.optLong("size", -1)
                        if (size < 0 || size > Protocol.MAX_FILE) {
                            send(Protocol.message("cancel", "id" to message.optInt("id")))
                            continue
                        }
                        comingId = message.optInt("id")
                        comingName = Protocol.safeName(message.optString("name"))
                        comingSize = size
                        comingCame = 0
                        comingFile = File.createTempFile("coming", null, cacheDir)
                        comingOut = FileOutputStream(comingFile!!)
                    }
                    "end" -> {
                        if (message.optInt("id") != comingId) continue
                        val id = comingId
                        runCatching { comingOut?.close() }
                        val file = comingFile
                        comingOut = null
                        comingFile = null
                        comingId = -1
                        if (file == null || comingCame != comingSize) {
                            file?.delete(); continue
                        }
                        val saved = saveToDownloads(file, comingName)
                        file.delete()
                        if (saved != null) {
                            send(Protocol.message("got", "id" to id))
                            val open = PendingIntent.getActivity(
                                this@LinkService, notes.get() + 1,
                                Intent(Intent.ACTION_VIEW).setDataAndType(saved, mime(comingName))
                                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK),
                                PendingIntent.FLAG_IMMUTABLE
                            )
                            notify("received", comingName, "From ${laptopName ?: "your laptop"} · in Downloads", open)
                        } else {
                            send(Protocol.message("cancel", "id" to id))
                        }
                    }
                    "cancel" -> {
                        val id = message.optInt("id")
                        if (id == comingId) dropComing()
                        val name = synchronized(sending) { sending.remove(id) }
                        if (name != null) toast("${laptopName ?: "The laptop"} couldn’t take $name")
                    }
                    "got" -> {
                        val name = synchronized(sending) { sending.remove(message.optInt("id")) }
                        if (name != null) notify("sent", "Sent to ${laptopName ?: "your laptop"}", name, null)
                    }
                    "unpair" -> {
                        main.post { forget() }
                        return
                    }
                    else -> {}
                }
            }
        }

        private fun received(text: String, clip: Boolean) {
            if (text.isEmpty() || text.length > Protocol.MAX_TEXT) return
            val from = laptopName ?: "your laptop"
            if (clip) {
                main.post {
                    getSystemService(ClipboardManager::class.java)
                        ?.setPrimaryClip(ClipData.newPlainText("From $from", text))
                }
            }
            // A link, copied or sent: one tap opens it here (as Handoff does).
            if (Protocol.isLink(text)) {
                val title = if (clip) "Link copied on $from" else "Link from $from"
                notify("received", title, text.trim(), openLink(text.trim()))
            }
        }
    }

    private fun mime(name: String): String =
        MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase())
            ?: "application/octet-stream"

    /** Into Downloads/K-Isle, by the media store (no permission needed); its address. */
    private fun saveToDownloads(file: File, name: String): Uri? {
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, name)
            put(MediaStore.Downloads.MIME_TYPE, mime(name))
            put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/K-Isle")
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values) ?: return null
        return try {
            contentResolver.openOutputStream(uri)?.use { out -> file.inputStream().use { it.copyTo(out) } }
            contentResolver.update(uri, ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }, null, null)
            uri
        } catch (e: Exception) {
            contentResolver.delete(uri, null, null)
            null
        }
    }
}

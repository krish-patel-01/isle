// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.util.Base64
import org.json.JSONObject
import java.io.DataInputStream
import java.io.IOException
import java.io.OutputStream
import java.net.Inet4Address
import java.net.InetAddress
import java.nio.ByteBuffer
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * K-Isle's link, the phone's side (the laptop's is crates/isle-windows/src/link.rs): the phone listens on [PORT],
 * the laptop connects. Frames are a 4-byte big-endian length, then the bytes. The laptop's hello and the phone's
 * answer are JSON in the clear, each with 16 random bytes; every frame after is sealed with AES-256-GCM, a key for
 * each way made by HMAC-SHA256 from the shared secret and both sides' bytes, its nonce a count.
 */
object Protocol {
    const val PORT = 47829
    const val MAGIC = "kisle"
    const val VERSION = 1
    const val PAIR = "pair"
    const val MAX_FRAME = 1 shl 20
    const val CHUNK = 64 * 1024
    const val TAG = 16
    const val PIECE: Byte = 1
    const val MAX_TEXT = 256 * 1024
    const val MAX_FILE = 4_000_000_000L
    /** The most a frame may be before the laptop has shown it knows the secret: a stranger gets no megabyte held. */
    const val MAX_GREETING = 1024

    private val TO_PHONE = "laptop to phone".toByteArray()
    private val TO_LAPTOP = "phone to laptop".toByteArray()

    fun b64(bytes: ByteArray): String =
        Base64.encodeToString(bytes, Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP)

    fun unb64(text: String): ByteArray? = try {
        Base64.decode(text, Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP)
    } catch (e: IllegalArgumentException) {
        null
    }

    fun hmac(key: ByteArray, data: ByteArray): ByteArray {
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(key, "HmacSHA256"))
        return mac.doFinal(data)
    }

    /** The two ways' keys: what the phone sends with, and what it opens the laptop's frames with. */
    fun keys(secret: ByteArray, laptop: ByteArray, phone: ByteArray): Pair<Way, Way> {
        val base = hmac(secret, "k-isle link 1".toByteArray() + laptop + phone)
        return Way(hmac(base, TO_LAPTOP)) to Way(hmac(base, TO_PHONE))
    }

    fun writeFrame(out: OutputStream, bytes: ByteArray) {
        val all = ByteBuffer.allocate(4 + bytes.size).putInt(bytes.size).put(bytes).array()
        out.write(all)
        out.flush()
    }

    fun readFrame(input: DataInputStream, most: Int = MAX_FRAME + TAG + 5): ByteArray {
        val length = input.readInt()
        if (length < 0 || length > most) throw IOException("frame too big")
        val bytes = ByteArray(length)
        input.readFully(bytes)
        return bytes
    }

    /** A message: its kind in `t`, then its fields. */
    fun message(type: String, vararg fields: Pair<String, Any>): ByteArray {
        val json = JSONObject().put("t", type)
        for ((key, value) in fields) json.put(key, value)
        return json.toString().toByteArray()
    }

    fun piece(id: Int, bytes: ByteArray, length: Int): ByteArray {
        val buffer = ByteBuffer.allocate(5 + length)
        buffer.put(PIECE).putInt(id).put(bytes, 0, length)
        return buffer.array()
    }

    /** A pairing code's secret: the island's Phone code ends `#kisle=<secret>`. */
    fun pairingSecret(code: String): ByteArray? {
        val at = code.indexOf("#$MAGIC=")
        if (at < 0) return null
        val secret = unb64(code.substring(at + MAGIC.length + 2).trim())
        return secret?.takeIf { it.size == 32 }
    }

    /**
     * Whether [address] is on a network of the house (a home or office Wi-Fi, this phone's hotspot) as the laptop's
     * is (its share::is_private): never the mobile network's, where anyone on the internet might be.
     */
    fun isLocal(address: InetAddress?): Boolean {
        if (address !is Inet4Address) return false
        val b = address.address
        val first = b[0].toInt() and 0xff
        val second = b[1].toInt() and 0xff
        val shared = first == 100 && second in 64..127
        return address.isSiteLocalAddress || address.isLinkLocalAddress || shared
    }

    /** A name the laptop gave a file, made safe to save: no folders, no hidden or control characters, not too long. */
    fun safeName(raw: String): String {
        var name = raw.substringAfterLast('/').substringAfterLast('\\')
            .filter { !it.isISOControl() && it !in "<>:\"|?*" }
            .trim().trimStart('.').trim()
        if (name.length > 120) {
            val dot = name.lastIndexOf('.')
            val ext = if (dot > 0 && name.length - dot <= 12) name.substring(dot) else ""
            name = name.take(120 - ext.length) + ext
        }
        return name.ifBlank { "file" }
    }

    /** A name the other side gave itself, to show. */
    fun safeLabel(raw: String, otherwise: String): String =
        raw.filter { !it.isISOControl() }.trim().take(64).ifBlank { otherwise }

    fun isLink(text: String): Boolean {
        val t = text.trim()
        return (t.startsWith("https://") || t.startsWith("http://")) && t.none { it.isWhitespace() } && t.length < 4096
    }
}

/** One way's key, and the count of frames sealed or opened with it. */
class Way(key: ByteArray) {
    private val key = SecretKeySpec(key, "AES")
    private var count = 0L

    private fun nonce(): ByteArray = ByteBuffer.allocate(12).putInt(0).putLong(count).array()

    fun seal(plain: ByteArray): ByteArray {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key, GCMParameterSpec(Protocol.TAG * 8, nonce()))
        val sealed = cipher.doFinal(plain)
        count++
        return sealed
    }

    /** Null if it was not sealed with this key, as the next in turn. */
    fun open(sealed: ByteArray): ByteArray? = try {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(Protocol.TAG * 8, nonce()))
        val plain = cipher.doFinal(sealed)
        count++
        plain
    } catch (e: Exception) {
        null
    }
}

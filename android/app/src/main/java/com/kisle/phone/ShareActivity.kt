// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.app.Activity
import android.content.ClipData
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.util.Log
import android.widget.Toast

/** Share → K-Isle from any app: a link, text or files on to the laptop. It shows nothing but a word of how it went. */
class ShareActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        handle(intent)
        finish()
    }

    @Suppress("DEPRECATION")
    private fun handle(intent: Intent) {
        if (Store.laptop(this) == null) {
            Toast.makeText(this, "Pair K-Isle with your laptop first", Toast.LENGTH_LONG).show()
            startActivity(Intent(this, MainActivity::class.java))
            return
        }
        val uris = mutableListOf<Uri>()
        when (intent.action) {
            Intent.ACTION_SEND -> (intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM))?.let(uris::add)
            Intent.ACTION_SEND_MULTIPLE ->
                intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)?.let(uris::addAll)
        }
        val name = LinkService.laptopName ?: Store.laptop(this)?.name ?: "your laptop"
        val connected = LinkService.status == LinkService.Status.Connected
        if (uris.isNotEmpty()) {
            val clip = ClipData.newRawUri("files", uris[0])
            for (uri in uris.drop(1)) clip.addItem(ClipData.Item(uri))
            val send = Intent(LinkService.ACTION_SEND).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            send.clipData = clip
            try {
                LinkService.start(this, send)
            } catch (refused: SecurityException) {
                // The sharing app let this screen read the files but not pass that on: without the grant,
                // the service can still read what is K-Isle's own (its Downloads), and says what it can't.
                Log.w("k-isle", "share grant refused: $refused")
                try {
                    send.removeFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    LinkService.start(this, send)
                } catch (again: SecurityException) {
                    Toast.makeText(this, "K-Isle couldn’t read that", Toast.LENGTH_LONG).show()
                    return
                }
            }
            if (connected) {
                val count = if (uris.size == 1) "1 file" else "${uris.size} files"
                Toast.makeText(this, "Sending $count to $name", Toast.LENGTH_SHORT).show()
            }
            return
        }
        val text = intent.getStringExtra(Intent.EXTRA_TEXT)?.trim()
        if (text.isNullOrEmpty()) return
        // A page shared from a browser is often its title, then its address: the address is what opens.
        val link = text.split(Regex("\\s+")).lastOrNull { Protocol.isLink(it) }
        if (link != null && (Protocol.isLink(text) || text.length < 400)) {
            LinkService.sendText(this, link, "link")
        } else {
            LinkService.sendText(this, text, "text")
        }
        if (connected) Toast.makeText(this, "Sent to $name", Toast.LENGTH_SHORT).show()
    }
}

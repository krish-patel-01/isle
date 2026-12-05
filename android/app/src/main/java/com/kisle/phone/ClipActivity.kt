// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.app.Activity
import android.content.ClipboardManager
import android.os.Bundle
import android.widget.Toast

/**
 * The clipboard on to the laptop, from the Quick Settings tile or the notification. Android lets only the app in
 * front read the clipboard, so this comes in front for a moment, unseen, reads it once it has the focus, and goes.
 */
class ClipActivity : Activity() {
    private var done = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        overrideActivityTransition(OVERRIDE_TRANSITION_OPEN, 0, 0)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!hasFocus || done) return
        done = true
        val text = getSystemService(ClipboardManager::class.java)?.primaryClip
            ?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString()
        when {
            Store.laptop(this) == null -> Toast.makeText(this, "Pair K-Isle with your laptop first", Toast.LENGTH_SHORT).show()
            text.isNullOrEmpty() -> Toast.makeText(this, "Nothing copied", Toast.LENGTH_SHORT).show()
            LinkService.status != LinkService.Status.Connected -> {
                LinkService.start(this)
                Toast.makeText(this, "${Store.laptop(this)?.name ?: "The laptop"} isn’t connected", Toast.LENGTH_SHORT).show()
            }
            else -> {
                LinkService.sendText(this, text, "clip")
                Toast.makeText(this, "Clipboard sent to ${LinkService.laptopName ?: "your laptop"}", Toast.LENGTH_SHORT).show()
            }
        }
        finish()
        overrideActivityTransition(OVERRIDE_TRANSITION_CLOSE, 0, 0)
    }
}

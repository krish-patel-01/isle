// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.util.Log
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning

/** K-Isle on the phone: whether the laptop is paired and here, pairing by the island's code, and a way to forget it. */
class MainActivity : Activity() {
    private lateinit var title: TextView
    private lateinit var detail: TextView
    private lateinit var dot: View
    private lateinit var primary: Button
    private lateinit var clipboard: Button
    private lateinit var unpair: Button

    private val dp get() = resources.displayMetrics.density

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContentView(build())
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
        }
        if (Store.laptop(this) != null) LinkService.start(this)
    }

    override fun onResume() {
        super.onResume()
        LinkService.listener = { runOnUiThread { show() } }
        show()
    }

    override fun onPause() {
        LinkService.listener = null
        super.onPause()
    }

    private fun px(value: Int) = (value * dp).toInt()

    private fun build(): View {
        val column = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(px(24), px(56), px(24), px(24))
            setBackgroundColor(BACKGROUND)
        }
        column.addView(TextView(this).apply {
            text = "K-Isle"
            setTextColor(Color.WHITE)
            textSize = 30f
            typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
        })
        column.addView(TextView(this).apply {
            text = "Your phone and your laptop, as one"
            setTextColor(MUTED)
            textSize = 15f
            setPadding(0, px(4), 0, px(28))
        })
        // The card: a dot, the laptop's name, how it is.
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(px(20), px(20), px(20), px(20))
            background = GradientDrawable().apply {
                cornerRadius = 28 * dp
                setColor(CARD)
            }
        }
        val row = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        dot = View(this).apply {
            layoutParams = LinearLayout.LayoutParams(px(10), px(10)).apply { marginEnd = px(10) }
        }
        title = TextView(this).apply {
            setTextColor(Color.WHITE)
            textSize = 20f
            typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
        }
        row.addView(dot)
        row.addView(title)
        card.addView(row)
        detail = TextView(this).apply {
            setTextColor(MUTED)
            textSize = 14f
            setPadding(0, px(8), 0, 0)
            setLineSpacing(0f, 1.15f)
        }
        card.addView(detail)
        column.addView(card)

        primary = pill("Pair with your laptop", filled = true) { scan() }
        clipboard = pill("Send clipboard to laptop", filled = false) { sendClipboard() }
        unpair = pill("Unpair", filled = false) { confirmUnpair() }
        for (button in listOf(primary, clipboard, unpair)) column.addView(button)

        column.addView(TextView(this).apply {
            text = "Share anything to K-Isle from any app to send it to the laptop. " +
                "Add the “Send clipboard” tile to Quick Settings for one-tap copying. " +
                "Text you copy on the laptop is ready to paste here."
            setTextColor(MUTED)
            textSize = 13f
            setPadding(px(4), px(28), px(4), 0)
            setLineSpacing(0f, 1.2f)
        })
        return ScrollView(this).apply {
            setBackgroundColor(BACKGROUND)
            addView(column, ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        }
    }

    private fun pill(words: String, filled: Boolean, click: () -> Unit) = Button(this).apply {
        text = words
        isAllCaps = false
        textSize = 16f
        setTextColor(if (filled) Color.BLACK else Color.WHITE)
        background = GradientDrawable().apply {
            cornerRadius = 100 * dp
            setColor(if (filled) Color.WHITE else CARD)
        }
        stateListAnimator = null
        layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, px(54)).apply {
            topMargin = px(12)
        }
        setOnClickListener { click() }
    }

    private fun show() {
        val laptop = Store.laptop(this)
        val status = LinkService.status
        val (words, more, colour) = when {
            laptop == null && status == LinkService.Status.Pairing -> Triple(
                "Pairing…",
                "Keep the island’s Phone code open. The laptop and this phone need the same Wi-Fi, or the laptop on this phone’s hotspot.",
                AMBER,
            )
            laptop == null -> Triple(
                "No laptop paired",
                "On the laptop: K-Isle Settings → Pages → Phone → Pair. Then tap the button below and scan the code on the island.",
                MUTED,
            )
            status == LinkService.Status.Connected -> Triple(
                LinkService.laptopName ?: laptop.name,
                "Connected. Files, links and copies go between them.",
                GREEN,
            )
            else -> Triple(
                laptop.name,
                "Not connected. Turn on this phone’s hotspot for the laptop, or join the same Wi-Fi.",
                AMBER,
            )
        }
        title.text = words
        detail.text = more
        dot.background = GradientDrawable().apply {
            shape = GradientDrawable.OVAL
            setColor(colour)
        }
        // Paired, the code can still be scanned again: a laptop that forgot this phone pairs anew.
        primary.text = if (laptop == null) "Pair with your laptop" else "Pair again"
        primary.visibility = if (laptop == null || status != LinkService.Status.Connected) View.VISIBLE else View.GONE
        clipboard.visibility = if (laptop != null) View.VISIBLE else View.GONE
        unpair.visibility = if (laptop != null) View.VISIBLE else View.GONE
    }

    private fun scan() {
        val options = GmsBarcodeScannerOptions.Builder().setBarcodeFormats(Barcode.FORMAT_QR_CODE).build()
        GmsBarcodeScanning.getClient(this, options).startScan()
            .addOnSuccessListener { code ->
                val raw = code.rawValue.orEmpty()
                val secret = Protocol.pairingSecret(raw)
                Log.i("k-isle", "scanned ${raw.length} chars, type ${code.valueType}, fragment ${raw.contains('#')}, pairing code ${secret != null}")
                if (secret == null) {
                    Toast.makeText(this, "That isn’t the island’s Phone code", Toast.LENGTH_LONG).show()
                    return@addOnSuccessListener
                }
                LinkService.start(this, Intent(LinkService.ACTION_PAIR).putExtra(LinkService.EXTRA_SECRET, secret))
                show()
            }
            .addOnCanceledListener { Log.i("k-isle", "scan cancelled") }
            .addOnFailureListener {
                Log.w("k-isle", "scanner failed: $it")
                Toast.makeText(this, "The scanner couldn’t start: ${it.message}", Toast.LENGTH_LONG).show()
            }
    }

    private fun sendClipboard() {
        val text = getSystemService(ClipboardManager::class.java)?.primaryClip
            ?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString()
        if (text.isNullOrEmpty()) {
            Toast.makeText(this, "Nothing copied", Toast.LENGTH_SHORT).show()
            return
        }
        LinkService.sendText(this, text, "clip")
        Toast.makeText(this, "Sent to ${LinkService.laptopName ?: "your laptop"}", Toast.LENGTH_SHORT).show()
    }

    private fun confirmUnpair() {
        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle("Unpair the laptop?")
            .setMessage("It is forgotten here and on the laptop. Pair again with the island’s Phone code.")
            .setNegativeButton("Cancel", null)
            .setPositiveButton("Unpair") { _, _ ->
                if (LinkService.status == LinkService.Status.Connected) {
                    LinkService.start(this, Intent(LinkService.ACTION_UNPAIR))
                } else {
                    Store.forget(this)
                    stopService(Intent(this, LinkService::class.java))
                }
                window.decorView.postDelayed({ show() }, 500)
            }
            .show()
    }

    companion object {
        val BACKGROUND = Color.rgb(10, 10, 12)
        val CARD = Color.rgb(28, 28, 32)
        val MUTED = Color.rgb(150, 150, 158)
        val GREEN = Color.rgb(0x30, 0xd1, 0x58)
        val AMBER = Color.rgb(0xff, 0x9f, 0x0a)
    }
}

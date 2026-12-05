// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.app.PendingIntent
import android.content.Intent
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/** Quick Settings' "Send clipboard": one tap, and what is copied here is on the laptop's clipboard. */
class ClipTile : TileService() {
    override fun onStartListening() {
        qsTile?.apply {
            state = if (LinkService.status == LinkService.Status.Connected) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
            subtitle = LinkService.laptopName ?: "Not connected"
            updateTile()
        }
    }

    override fun onClick() {
        val intent = Intent(this, ClipActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        startActivityAndCollapse(PendingIntent.getActivity(this, 0, intent, PendingIntent.FLAG_IMMUTABLE))
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 the K-Isle authors

package com.kisle.phone

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** The phone started, or the app was updated: a paired phone listens for its laptop again. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (Store.laptop(context) != null) LinkService.start(context)
    }
}

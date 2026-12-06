package dev.pickforge.pickscribe

import android.content.Context
import android.os.Build
import android.os.PowerManager

/** Android's thermal status, from 0 for a cool phone. Whisper uses fewer threads once it throttles. */
fun Context.thermalStatus(): Int =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        getSystemService(PowerManager::class.java).currentThermalStatus
    } else {
        0
    }

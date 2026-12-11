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

/**
 * Tracks Android's thermal status via PowerManager's push listener (API 29+) so streaming audio
 * chunks never poll Binder every 100 ms.
 */
class ThermalMonitor(context: Context) {
    private val power = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        context.getSystemService(PowerManager::class.java)
    } else {
        null
    }

    @Volatile
    var status: Int = 0
        private set

    private val listener = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        PowerManager.OnThermalStatusChangedListener { next -> status = next }
    } else {
        null
    }

    fun start() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && power != null && listener != null) {
            status = power.currentThermalStatus
            power.addThermalStatusListener(listener)
        }
    }

    fun stop() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && power != null && listener != null) {
            power.removeThermalStatusListener(listener)
        }
    }
}

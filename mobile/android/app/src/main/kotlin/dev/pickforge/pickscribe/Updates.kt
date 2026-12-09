package dev.pickforge.pickscribe

import android.app.Activity
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentSender
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.lang.ref.WeakReference
import java.util.concurrent.Executors

/**
 * Hands an update that the Dart side downloaded and checked to the system installer, through
 * a PackageInstaller session. ACTION_VIEW on a FileProvider URI also works on Android 14 to
 * 16, but Android deprecated it for APKs in Android 10. A session needs no content provider,
 * fails unless the APK is PickScribe itself, and reports cancels and failures back here.
 * Android always asks the user to confirm, and refuses an APK signed with another key or
 * with a lower version code. Only the main screen calls this, never the dictation service.
 */
object Updates {
    private val main = Handler(Looper.getMainLooper())
    private val worker = Executors.newSingleThreadExecutor()
    private var channel: MethodChannel? = null
    private var foreground: WeakReference<Activity>? = null

    // The system's confirmation screen, until a resumed activity can show it.
    private var confirm: Intent? = null

    @Volatile
    private var session = -1

    fun attach(activity: Activity, channel: MethodChannel) {
        this.channel = channel
        channel.setMethodCallHandler { call, result -> handle(activity, call, result) }
    }

    /** Shows a confirmation that arrived while the screen was in the background. */
    fun resumed(activity: Activity) {
        foreground = WeakReference(activity)
        showConfirm(activity)
    }

    fun paused() {
        foreground = null
    }

    private fun handle(activity: Activity, call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "canInstall" -> result.success(canInstall(activity))
            "openInstallSettings" -> {
                activity.startActivity(installSettings(activity))
                result.success(null)
            }
            "install" -> install(activity.applicationContext, call.argument<String>("path"), result)
            else -> result.notImplemented()
        }
    }

    private fun canInstall(context: Context) =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.O || context.packageManager.canRequestPackageInstalls()

    private fun installSettings(context: Context) =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:${context.packageName}"))
        } else {
            Intent(Settings.ACTION_SECURITY_SETTINGS)
        }

    private fun install(context: Context, path: String?, result: MethodChannel.Result) {
        val apk = path?.let { File(it).canonicalFile }
        if (apk == null || !apk.startsWith(context.cacheDir.canonicalFile) || !apk.isFile) {
            result.error("install", "The update file is missing.", null)
            return
        }
        worker.execute {
            val installer = context.packageManager.packageInstaller
            // A session that the user never confirmed would only wait forever.
            if (session >= 0) runCatching { installer.abandonSession(session) }
            session = -1
            try {
                val id = installer.createSession(params(context, apk.length()))
                session = id
                installer.openSession(id).use { open ->
                    apk.inputStream().use { input ->
                        open.openWrite("base.apk", 0, apk.length()).use { output ->
                            input.copyTo(output)
                            open.fsync(output)
                        }
                    }
                    open.commit(statusSender(context, id))
                }
                main.post { result.success(null) }
            } catch (error: Exception) {
                if (session >= 0) runCatching { installer.abandonSession(session) }
                session = -1
                main.post { result.error("install", "Could not open the installer.", error.message) }
            }
        }
    }

    private fun params(context: Context, size: Long) =
        PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
            // The install fails when the APK is another app.
            setAppPackageName(context.packageName)
            setSize(size)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                setInstallReason(PackageManager.INSTALL_REASON_USER)
            }
            // From Android 12 an app may update itself without asking. PickScribe always asks.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_REQUIRED)
            }
        }

    // The installer fills in the status, so the intent is mutable. It names the receiver, and
    // the receiver is not exported, so no other app can send it a status.
    private fun statusSender(context: Context, id: Int): IntentSender {
        val intent = Intent(context, InstallReceiver::class.java)
        val mutable = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) PendingIntent.FLAG_MUTABLE else 0
        return PendingIntent.getBroadcast(context, id, intent, PendingIntent.FLAG_UPDATE_CURRENT or mutable)
            .intentSender
    }

    fun onStatus(intent: Intent) {
        if (intent.getIntExtra(PackageInstaller.EXTRA_SESSION_ID, -1) != session) return
        when (val status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                confirm = confirmIntent(intent)
                foreground?.get()?.let(::showConfirm)
            }
            PackageInstaller.STATUS_SUCCESS -> session = -1
            else -> {
                session = -1
                confirm = null
                channel?.invokeMethod("installEnded", status)
            }
        }
    }

    private fun confirmIntent(intent: Intent): Intent? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(Intent.EXTRA_INTENT)
        }

    // Started from a resumed activity, so Android's limits on background starts never apply.
    private fun showConfirm(activity: Activity) {
        val intent = confirm ?: return
        confirm = null
        activity.startActivity(intent)
    }
}

/** Gets the PackageInstaller status of an update. */
class InstallReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) = Updates.onStatus(intent)
}

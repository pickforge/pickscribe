package dev.pickforge.pickscribe

import android.app.Application
import android.content.ComponentCallbacks2
import io.flutter.FlutterInjector
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.embedding.engine.FlutterEngineCache
import io.flutter.embedding.engine.dart.DartExecutor
import io.flutter.plugin.common.MethodChannel

/**
 * Starts one Flutter engine per process. The settings screen draws with it, and the
 * dictation service calls the Dart pipeline on it, so both share the same Dart state.
 */
class PickScribeApplication : Application() {
    override fun onCreate() {
        super.onCreate()
        val loader = FlutterInjector.instance().flutterLoader()
        loader.startInitialization(this)
        loader.ensureInitializationComplete(this, null)
        val engine = FlutterEngine(this)
        engine.dartExecutor.executeDartEntrypoint(DartExecutor.DartEntrypoint.createDefault())
        FlutterEngineCache.getInstance().put(ENGINE_ID, engine)
    }

    @Suppress("DEPRECATION")
    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        // Release idle Whisper/Nemotron models and the NPU session immediately under memory
        // pressure so Android's LMKD does not kill the accessibility service.
        if (level >= ComponentCallbacks2.TRIM_MEMORY_BACKGROUND ||
            level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW ||
            level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL
        ) {
            val engine = FlutterEngineCache.getInstance().get(ENGINE_ID) ?: return
            MethodChannel(engine.dartExecutor.binaryMessenger, DictationService.PIPELINE_CHANNEL)
                .invokeMethod("rest", null)
        }
    }

    companion object {
        const val ENGINE_ID = "main"
    }
}

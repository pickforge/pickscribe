plugins {
    id("com.android.application")
    // The Flutter Gradle Plugin must be applied after the Android and Kotlin Gradle plugins.
    id("dev.flutter.flutter-gradle-plugin")
}

android {
    namespace = "dev.pickforge.pickscribe"
    compileSdk = flutter.compileSdkVersion
    ndkVersion = flutter.ndkVersion

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    defaultConfig {
        applicationId = "dev.pickforge.pickscribe"
        minSdk = flutter.minSdkVersion
        targetSdk = flutter.targetSdkVersion
        // Uses the version code from pubspec.yaml. When using split APKs, 1000 * ABI_VERSION
        // is added automatically by Flutter. (https://developer.android.com/studio/build/configure-apk-splits#configure-APK-versions)
        // You can force using the value of versionCode by specifying the `-P force-version-code-ignoring-abi=true`
        // flag during build.
        versionCode = flutter.versionCode
        versionName = flutter.versionName
        ndk {
            // arm64 for phones, x86_64 for the emulator.
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
        // With Qualcomm's Hexagon SDK, Whisper also builds for the NPU of Snapdragon phones.
        System.getenv("HEXAGON_SDK_ROOT")?.let { sdk ->
            externalNativeBuild { cmake { arguments += "-DHEXAGON_SDK_ROOT=$sdk" } }
        }
    }

    externalNativeBuild {
        cmake {
            path = file("src/main/cpp/CMakeLists.txt")
            // The NPU backend needs CMake 3.22.2 or newer.
            version = "4.1.2"
        }
    }

    packaging {
        // The NPU reads its code from the library folder on disk, not from inside the APK.
        jniLibs { useLegacyPackaging = true }
    }

    // The release workflow signs with the Pickforge release key. Local release builds use the
    // debug key, so `flutter run --release` works.
    val releaseKeystore = System.getenv("LALIA_KEYSTORE") ?: System.getenv("PICKSCRIBE_KEYSTORE")
    val keystorePassword =
        System.getenv("LALIA_KEYSTORE_PASSWORD") ?: System.getenv("PICKSCRIBE_KEYSTORE_PASSWORD")
    signingConfigs {
        if (releaseKeystore != null) {
            create("release") {
                storeFile = file(releaseKeystore)
                storeType = "PKCS12"
                storePassword = keystorePassword
                keyAlias = "pickscribe"
                keyPassword = keystorePassword
            }
        }
    }

    buildTypes {
        release {
            signingConfig = signingConfigs.getByName(if (releaseKeystore != null) "release" else "debug")
        }
    }
}

kotlin {
    compilerOptions {
        jvmTarget = org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17
    }
}

flutter {
    source = "../.."
}

dependencies {
    testImplementation("junit:junit:4.13.2")
}

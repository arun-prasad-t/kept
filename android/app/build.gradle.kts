plugins {
    id("com.android.application")
}

val keptVersionName = (findProperty("keptVersionName") as String?) ?: "0.1.2"
val keptVersionCode = (findProperty("keptVersionCode") as String?)?.toIntOrNull() ?: 102

android {
    namespace = "app.kept.phone"
    compileSdk = 35

    defaultConfig {
        applicationId = "app.kept.phone"
        minSdk = 26
        targetSdk = 35
        versionCode = keptVersionCode
        versionName = keptVersionName
        ndk {
            abiFilters += "arm64-v8a"
        }
    }

    signingConfigs {
        // Same key on every GitHub build so a newer APK installs over the last one.
        // Passwords are the public Android debug passwords. This is not a Play key.
        create("sideload") {
            storeFile = rootProject.file("../signing/kept-android.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName("sideload")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    packaging {
        jniLibs {
            // Android only executes native code extracted next to the app.
            // The Rust program is shipped as libkept.so for that reason.
            useLegacyPackaging = true
        }
    }

    lint {
        abortOnError = true
    }
}

import java.util.Properties

plugins {
    id("com.android.application")
}

val keptVersionName = (findProperty("keptVersionName") as String?) ?: "0.2.0"
val keptVersionCode = (findProperty("keptVersionCode") as String?)?.toIntOrNull() ?: 200

val keystorePropsFile = rootProject.file("keystore.properties")
val keystoreProps = Properties().apply {
    if (keystorePropsFile.isFile) {
        keystorePropsFile.inputStream().use { load(it) }
    }
}

fun signingProp(propKey: String, envKey: String): String? {
    val fromFile = keystoreProps.getProperty(propKey)?.trim()
    if (!fromFile.isNullOrEmpty()) return fromFile
    val fromEnv = System.getenv(envKey)?.trim()
    return if (fromEnv.isNullOrEmpty()) null else fromEnv
}

val releaseStoreFile = signingProp("storeFile", "KEPT_STORE_FILE")
val releaseStorePassword = signingProp("storePassword", "KEPT_STORE_PASSWORD")
val releaseKeyAlias = signingProp("keyAlias", "KEPT_KEY_ALIAS")
val releaseKeyPassword = signingProp("keyPassword", "KEPT_KEY_PASSWORD")
val hasReleaseKey = releaseStoreFile != null
    && releaseStorePassword != null
    && releaseKeyAlias != null
    && releaseKeyPassword != null
    && file(releaseStoreFile).isFile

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
        // Sideload key used when no Play Store upload key is configured.
        create("sideload") {
            storeFile = rootProject.file("../signing/kept-android.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
        if (hasReleaseKey) {
            create("release") {
                storeFile = file(releaseStoreFile!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            signingConfig = if (hasReleaseKey) {
                signingConfigs.getByName("release")
            } else {
                signingConfigs.getByName("sideload")
            }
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
        disable += setOf("ScopedStorage")
    }
}

dependencies {
    implementation(platform("org.jetbrains.kotlin:kotlin-bom:1.8.22"))
    implementation("androidx.core:core:1.13.1")
    implementation("com.android.billingclient:billing:7.1.1")
}

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val releaseKeystorePath = System.getenv("RUSTMOTE_KEYSTORE_PATH")

android {
    namespace = "dev.rustmote.android"
    compileSdk = 36

    defaultConfig {
        applicationId = "dev.rustmote.android"
        minSdk = 26
        targetSdk = 35
        versionCode = 2
        versionName = "0.1.0"

        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    signingConfigs {
        if (!releaseKeystorePath.isNullOrBlank()) {
            create("release") {
                storeFile = file(releaseKeystorePath)
                storePassword = System.getenv("RUSTMOTE_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("RUSTMOTE_KEY_ALIAS")
                keyPassword = System.getenv("RUSTMOTE_KEY_PASSWORD")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // CI/local release packaging: use the provided release keystore when
            // configured, otherwise fall back to the standard debug keystore so
            // the APK is signed and directly installable for sideload testing.
            signingConfig = if (!releaseKeystorePath.isNullOrBlank()) {
                signingConfigs.getByName("release")
            } else {
                signingConfigs.getByName("debug")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    buildFeatures {
        buildConfig = true
    }
}

tasks.register("printJniHint") {
    doLast {
        println("Build the JNI library with: cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build -p rustmote-android-bridge")
    }
}

dependencies {
    implementation("com.google.zxing:core:3.5.3")
    testImplementation("junit:junit:4.13.2")
}

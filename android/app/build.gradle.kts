plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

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

    buildTypes {
        release {
            isMinifyEnabled = false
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

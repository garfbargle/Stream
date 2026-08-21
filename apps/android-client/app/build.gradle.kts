plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "com.stream.client"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.stream.client"
        minSdk = 29 // pointer capture, MediaCodec low-latency, DeX targets are all ≥ 29
        targetSdk = 35
        // Library rejects a release whose versionCode does not increase over the
        // currently published one — bump this with every release.
        versionCode = 2
        versionName = "0.2.0"
    }

    buildTypes {
        release {
            // No signingConfig on purpose: `assembleRelease` must produce
            // app-release-unsigned.apk, which Library signs and publishes.
            // Never add a production key here (see .library.json).
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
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
        compose = true
    }
    packaging {
        jniLibs.useLegacyPackaging = false
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.8.7")
    implementation("androidx.activity:activity-compose:1.9.3")
    implementation(platform("androidx.compose:compose-bom:2024.12.01"))
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.window:window:1.3.0")
    implementation("androidx.security:security-crypto:1.1.0-alpha06")
    // UniFFI-generated bindings require JNA.
    implementation("net.java.dev.jna:jna:5.15.0@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")
}

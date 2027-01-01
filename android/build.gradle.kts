plugins {
    id("com.android.application") version "9.1.1"
    id("org.jetbrains.kotlin.plugin.compose") version "2.2.10"
}
android {
    namespace = "dev.turbinebmw.tj"
    compileSdk = 36
    defaultConfig {
        minSdk = 31
        targetSdk = 36
        versionCode = 10
        versionName = "0.10"
    }
    buildTypes {
        create("personal") {
            initWith(getByName("release"))
            signingConfig = signingConfigs.getByName("debug")
            matchingFallbacks += "release"
        }
    }
    buildFeatures { compose = true }
}
dependencies {
    // One HTTP/2 connection for every request, which Android's own client can't do.
    implementation("com.squareup.okhttp3:okhttp:5.4.0")
    testImplementation("junit:junit:4.13.2")
    // The real one: Android's is a stub in unit tests.
    testImplementation("org.json:json:20250517")
    implementation("androidx.activity:activity-compose:1.11.0")
    implementation("androidx.compose.material3:material3:1.4.0")
    implementation("androidx.compose.material:material-icons-core:1.7.8")
    // Where the fold is, and whether it is half open.
    implementation("androidx.window:window:1.5.0")
    implementation("androidx.work:work-runtime:2.10.0")
    // Wakes the app for alerts. The relay says which Firebase project, so there's no google-services.json.
    implementation("com.google.firebase:firebase-messaging:26.0.3")
    // Google's QR scanner UI from Play services: no camera permission or camera code in the app.
    implementation("com.google.android.gms:play-services-code-scanner:16.1.0")
}

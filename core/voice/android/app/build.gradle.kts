plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

val voiceVersionCode = 3
val voiceVersionName = "0.2.1"
val versionAssets = layout.buildDirectory.dir("generated/voiceVersion")
val generateVoiceVersion by tasks.registering {
    inputs.property("versionCode", voiceVersionCode)
    inputs.property("versionName", voiceVersionName)
    outputs.dir(versionAssets)
    doLast {
        val metadata = versionAssets.get().file("rdreh-version.json").asFile
        metadata.parentFile.mkdirs()
        metadata.writeText("""{"version_code":$voiceVersionCode,"version_name":"$voiceVersionName"}""")
    }
}

android {
    namespace = "com.rdreh.voice"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.rdreh.voice"
        minSdk = 26
        targetSdk = 35
        versionCode = voiceVersionCode
        versionName = voiceVersionName
    }
    sourceSets["main"].assets.srcDir(versionAssets)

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
}

tasks.named("preBuild") { dependsOn(generateVoiceVersion) }

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("androidx.appcompat:appcompat:1.7.0")
    implementation("androidx.media:media:1.7.0")
}

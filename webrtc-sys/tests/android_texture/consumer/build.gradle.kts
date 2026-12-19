plugins {
    id("com.android.application") version "8.2.2"
}

android {
    namespace = "io.livekit.jni.consumer"
    compileSdk = 34
    defaultConfig {
        minSdk = 21
        targetSdk = 34
    }
    flavorDimensions += "input"
    productFlavors {
        create("unprotected") { dimension = "input" }
        create("embedded") { dimension = "input" }
        create("aar") { dimension = "input" }
        create("missingJniZeroEmbedded") { dimension = "input" }
        create("missingJniZeroAar") { dimension = "input" }
    }
    buildTypes {
        getByName("release") {
            isMinifyEnabled = true
            proguardFiles("missing-classes.pro")
        }
    }
}

dependencies {
    "unprotectedImplementation"(files("unmodified.jar"))
    "embeddedImplementation"(files("protected.jar"))
    "aarImplementation"(files("unmodified.jar", "ffi.aar"))
    "missingJniZeroEmbeddedImplementation"(files("partial.jar"))
    "missingJniZeroAarImplementation"(files("unmodified.jar", "partial.aar"))
}

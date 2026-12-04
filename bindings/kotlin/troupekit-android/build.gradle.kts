plugins {
    id("com.android.library")
}

android {
    namespace = "dev.troupekit.android"
    compileSdk = 37

    defaultConfig {
        minSdk = 26
        aarMetadata {
            minCompileSdk = 35
        }
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets {
        getByName("main").kotlin.directories += "src/main/kotlin"
        getByName("test").kotlin.directories += "src/test/kotlin"
        getByName("androidTest").kotlin.directories += "src/androidTest/kotlin"
    }
}

kotlin {
    jvmToolchain(17)
}

dependencies {
    api(project(":troupekit"))
    api("com.google.ai.edge.litertlm:litertlm-android:0.20.0")
    testImplementation(kotlin("test-junit"))
    androidTestImplementation(kotlin("test-junit"))
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("junit:junit:4.13.2")
}

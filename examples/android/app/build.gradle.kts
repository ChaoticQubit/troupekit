plugins {
    id("com.android.application")
}

android {
    namespace = "dev.troupekit.demo"
    compileSdk = 37

    defaultConfig {
        applicationId = "dev.troupekit.demo"
        minSdk = 26
        targetSdk = 37
        versionCode = 1
        versionName = "0.4.0"
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets {
        getByName("main").kotlin.directories += "src/main/kotlin"
        getByName("main").assets.directories += "../../../crates/troupekit/examples/support"
        getByName("debug").kotlin.directories += "src/debug/kotlin"
        getByName("release").kotlin.directories += "src/release/kotlin"
        getByName("test").kotlin.directories += "src/test/kotlin"
    }

    testOptions {
        unitTests.all {
            val repo = rootDir.resolve("../..").canonicalFile
            it.systemProperty("troupekit.repo", repo.path)
            it.systemProperty("jna.library.path", repo.resolve("target/release").path)
        }
    }

    androidResources {
        ignoreAssetsPattern = "!.svn:!.git:!.ds_store:!*.scc:.*:<dir>_*:!CVS:!thumbs.db:!picasa.ini:!*~:!*.rs"
    }
}

kotlin {
    jvmToolchain(17)
}

dependencies {
    implementation("org.troupekit:troupekit-android")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    testImplementation(kotlin("test-junit"))
    testImplementation("net.java.dev.jna:jna:5.19.1")
}

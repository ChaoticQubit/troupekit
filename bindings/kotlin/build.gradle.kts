buildscript {
    repositories {
        mavenCentral()
    }
    dependencies {
        classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:2.5.0")
    }
}

plugins {
    id("com.android.library") version "9.5.3" apply false
}

subprojects {
    group = providers.gradleProperty("troupekitGroup").get()
    version = providers.gradleProperty("troupekitVersion").getOrElse("0.4.0")
}

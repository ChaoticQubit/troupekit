plugins {
    id("com.android.library") version "8.13.2" apply false
    id("org.jetbrains.kotlin.android") version "2.4.21" apply false
}

subprojects {
    group = providers.gradleProperty("troupekitGroup").get()
    version = providers.gradleProperty("troupekitVersion").getOrElse("0.4.0")
}

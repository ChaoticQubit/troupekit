plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
    `maven-publish`
}

val repo: File = rootDir.resolve("../..").canonicalFile

android {
    namespace = "dev.troupekit"
    compileSdk = 35

    defaultConfig {
        minSdk = 26
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        consumerProguardFiles("consumer-rules.pro")
    }

    publishing {
        singleVariant("release") {
            withSourcesJar()
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets {
        getByName("main").java.srcDirs("src/main/kotlin")
        getByName("test").java.srcDirs("src/test/kotlin", "src/sharedTest/kotlin")
        getByName("androidTest") {
            java.srcDirs("src/androidTest/kotlin", "src/sharedTest/kotlin")
            assets.srcDirs(
                repo.resolve("crates/troupekit-ffi-core/contract"),
                repo.resolve("crates/troupekit-py/tests/fixtures"),
            )
        }
    }

    testOptions {
        unitTests.all {
            it.systemProperty("troupekit.repo", repo.path)
            it.systemProperty("jna.library.path", repo.resolve("target/release").path)
        }
    }
}

kotlin {
    jvmToolchain(17)
}

dependencies {
    api("net.java.dev.jna:jna:5.19.1@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    testImplementation("net.java.dev.jna:jna:5.19.1")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test:runner:1.6.2")
}

val javadocPlaceholder by tasks.registering(Jar::class) {
    archiveClassifier.set("javadoc")
    from(rootDir.resolve("JAVADOC.md")) {
        rename { "README.md" }
    }
}

afterEvaluate {
    publishing {
        publications {
            create<MavenPublication>("release") {
                from(components["release"])
                artifactId = "troupekit"
                artifact(javadocPlaceholder)
                pom {
                    name.set("troupekit")
                    description.set("Kotlin bindings for the Troupekit agent framework")
                    url.set("https://github.com/ChaoticQubit/troupekit")
                    licenses {
                        license {
                            name.set("MIT")
                            url.set("https://opensource.org/license/mit")
                        }
                        license {
                            name.set("Apache-2.0")
                            url.set("https://www.apache.org/licenses/LICENSE-2.0")
                        }
                    }
                    developers {
                        developer {
                            id.set("ChaoticQubit")
                            name.set("ChaoticQubit")
                            url.set("https://github.com/ChaoticQubit")
                        }
                    }
                    scm {
                        url.set("https://github.com/ChaoticQubit/troupekit")
                        connection.set("scm:git:https://github.com/ChaoticQubit/troupekit.git")
                        developerConnection.set("scm:git:ssh://git@github.com/ChaoticQubit/troupekit.git")
                    }
                }
            }
        }
        repositories {
            maven {
                name = "staging"
                url = uri(rootProject.layout.buildDirectory.dir("staging"))
            }
        }
    }
}

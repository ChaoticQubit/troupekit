plugins {
    id("com.android.library")
    `maven-publish`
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
                artifactId = "troupekit-android"
                artifact(javadocPlaceholder)
                pom {
                    name.set("troupekit-android")
                    description.set("Android on-device adapter for Troupekit")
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

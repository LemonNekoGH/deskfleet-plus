import java.io.File
import java.net.URI
import java.net.http.HttpClient
import java.net.http.HttpRequest
import java.net.http.HttpResponse

plugins {
    id("com.android.library")
}

abstract class StageEmbeddedScrcpyAssetTask : DefaultTask() {
    @get:OutputDirectory
    abstract val outputDir: DirectoryProperty

    @TaskAction
    fun stage() {
        val outDir = outputDir.get().asFile.apply { mkdirs() }
        val target = File(outDir, "scrcpy-server.jar")
        val client = HttpClient.newBuilder().followRedirects(HttpClient.Redirect.NORMAL).build()
        val url = "https://github.com/Genymobile/scrcpy/releases/download/v3.1/scrcpy-server-v3.1"
        val res = client.send(
            HttpRequest.newBuilder(URI.create(url)).build(),
            HttpResponse.BodyHandlers.ofFile(target.toPath()),
        )
        check(res.statusCode() in 200..299) { "Failed to download $url: HTTP ${res.statusCode()}" }
    }
}

android {
    namespace = "io.github.yet_another_ai.deskfleet.nativedesktop"
    compileSdk = 37

    defaultConfig {
        minSdk = 34
        consumerProguardFiles("consumer-rules.pro")
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_21
        targetCompatibility = JavaVersion.VERSION_21
    }

    sourceSets.getByName("main").java.srcDir(layout.buildDirectory.dir("generated/nsh/java").get().asFile)
}

androidComponents {
    onVariants { variant ->
        val capName = variant.name.replaceFirstChar { it.uppercaseChar() }
        val stageTask = tasks.register<StageEmbeddedScrcpyAssetTask>("stage${capName}EmbeddedScrcpyAsset")
        variant.sources.assets?.addGeneratedSourceDirectory(stageTask, StageEmbeddedScrcpyAssetTask::outputDir)
    }
}

// The published Cargo crate contains the Java runtime matching its JNI ABI.
// Generate it from Cargo.lock rather than vendoring or editing upstream sources.
val prepareNshSources by tasks.registering(Exec::class) {
    val repository = projectDir.canonicalFile.resolve("../../..").canonicalFile
    workingDir(repository)
    commandLine("node", repository.resolve("scripts/prepare-android-nsh.ts").absolutePath)
    inputs.files(repository.resolve("Cargo.lock"), repository.resolve("scripts/prepare-android-nsh.ts"))
    outputs.dir(layout.buildDirectory.dir("generated/nsh/java"))
}

tasks.named("preBuild") { dependsOn(prepareNshSources) }
dependencies {
    implementation(project(":capacitor-android"))
    implementation("androidx.appcompat:appcompat:1.8.0")
    implementation("androidx.activity:activity-ktx:1.13.1")
    implementation("androidx.coordinatorlayout:coordinatorlayout:1.4.0")
    implementation("androidx.core:core-ktx:1.20.0")
    implementation("com.google.android.material:material:1.14.0")
    implementation("com.google.firebase:firebase-analytics:24.0.0")
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20261213")
}

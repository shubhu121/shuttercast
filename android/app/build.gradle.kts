import org.gradle.api.DefaultTask
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.provider.MapProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.InputFiles
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.PathSensitive
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.TaskAction
import org.gradle.process.ExecOperations
import javax.inject.Inject

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "app.shuttercast"
    compileSdk = 35

    defaultConfig {
        applicationId = "app.shuttercast"
        minSdk = 28
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
        debug {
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

val rustTargets = mapOf("arm64-v8a" to "aarch64-linux-android")

fun ndkHome(): String {
    System.getenv("ANDROID_NDK_HOME")?.let { return it }
    val sdk = System.getenv("ANDROID_HOME")
        ?: System.getenv("ANDROID_SDK_ROOT")
        ?: error("set ANDROID_HOME or ANDROID_NDK_HOME")
    val installed = file("$sdk/ndk").listFiles()
        ?.filter { it.isDirectory }
        ?.maxByOrNull { it.name }
        ?: error("install the Android NDK with sdkmanager")
    return installed.absolutePath
}

fun ndkHost(): String =
    if (System.getProperty("os.name").startsWith("Mac")) "darwin-x86_64" else "linux-x86_64"

/** HIL-01/G44: injected ExecOperations works on both Gradle 8 and Gradle 9. */
abstract class CargoBuildTask : DefaultTask() {
    @get:Inject
    abstract val execOperations: ExecOperations

    @get:Input
    abstract val targets: MapProperty<String, String>

    @get:Input
    abstract val toolchain: Property<String>

    @get:Input
    abstract val clangApi: Property<String>

    @get:Internal
    abstract val workspace: DirectoryProperty

    @get:InputFiles
    @get:PathSensitive(PathSensitivity.RELATIVE)
    abstract val rustSources: ConfigurableFileCollection

    @get:OutputDirectory
    abstract val output: DirectoryProperty

    @TaskAction
    fun build() {
        val toolchain = toolchain.get()
        val api = clangApi.get()
        targets.get().forEach { (_, target) ->
            val clang = "$toolchain/${target}$api-clang"
            val key = target.replace('-', '_')
            execOperations.exec {
                workingDir = workspace.get().asFile
                environment("CARGO_TARGET_" + target.uppercase().replace('-', '_') + "_LINKER", clang)
                environment("CC_$key", clang)
                environment("AR_$key", "$toolchain/llvm-ar")
                environment("RANLIB_$key", "$toolchain/llvm-ranlib")
                commandLine(
                    System.getenv("CARGO") ?: "cargo",
                    "build",
                    "--release",
                    "-p",
                    "shuttercast-android",
                    "--target",
                    target,
                    "--target-dir",
                    output.get().asFile.absolutePath,
                )
            }
        }
    }
}

val rustOutput = layout.buildDirectory.dir("rust")
val ndkToolchain = provider { "${ndkHome()}/toolchains/llvm/prebuilt/${ndkHost()}/bin" }

val cargoBuild by tasks.registering(CargoBuildTask::class) {
    targets.set(rustTargets)
    toolchain.set(ndkToolchain)
    clangApi.set("26")
    workspace.set(layout.projectDirectory.dir("../.."))
    // A plain directory input can leave Gradle thinking cargoBuild is
    // UP-TO-DATE after Rust source edits; track every source file explicitly.
    rustSources.from(
        fileTree("../../crates") { include("**/*.rs", "**/*.slint", "**/*.svg", "**/*.png", "**/Cargo.toml") },
        layout.projectDirectory.file("../../Cargo.toml"),
        layout.projectDirectory.file("../../Cargo.lock"),
    )
    output.set(rustOutput)
}

val libcxxShared = provider {
    val host = ndkHost()
    file("${ndkHome()}/toolchains/llvm/prebuilt/$host/sysroot/usr/lib/aarch64-linux-android/libc++_shared.so")
}

val copyNativeLibraries by tasks.registering {
    dependsOn(cargoBuild)
    val output = rustOutput
    val destination = layout.projectDirectory.dir("src/main/jniLibs").asFile
    // Track the rebuilt Rust .so as an input so an UP-TO-DATE copy step
    // cannot leave a fresh cargoBuild output out of the APK.
    rustTargets.values.forEach { target ->
        inputs.file(provider {
            output.get().asFile.resolve("$target/release/libshuttercast_android.so")
        })
    }
    outputs.dir(destination)
    doLast {
        rustTargets.forEach { (abi, target) ->
            val library = output.get().asFile.resolve("$target/release/libshuttercast_android.so")
            val abiDirectory = destination.resolve(abi)
            abiDirectory.mkdirs()
            library.copyTo(abiDirectory.resolve(library.name), overwrite = true)
            // HIL-02: bundle libc++_shared.so when the NDK provides it so Slint's
            // prebuilt Skia can resolve std::__ndk1::__hash_memory (NDK r30+).
            val libcxx = libcxxShared.get()
            if (libcxx.isFile) {
                libcxx.copyTo(abiDirectory.resolve(libcxx.name), overwrite = true)
            }
        }
    }
}

tasks.named("preBuild") {
    dependsOn(copyNativeLibraries)
}

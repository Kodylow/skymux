import org.gradle.api.GradleException

plugins {
    id("com.android.application")
}

// The workspace Cargo.toml is the single source of the product version.
val workspaceVersion = providers
    .fileContents(rootProject.layout.projectDirectory.file("../../Cargo.toml"))
    .asText
    .get()
    .substringAfter("[workspace.package]")
    .substringBefore("\n[")
    .let { Regex("""(?m)^version\s*=\s*"(\d+)\.(\d+)\.(\d+)"""").find(it) }
    ?.destructured
    ?: throw GradleException("No [workspace.package] version = \"x.y.z\" in the root Cargo.toml")
val (versionMajor, versionMinor, versionPatch) = workspaceVersion

// -Pskymux.play=true builds the Google Play edition, which must not link to outside checkout.
val playStoreBuild = providers.gradleProperty("skymux.play").map(String::toBoolean).getOrElse(false)
if (!playStoreBuild && gradle.startParameter.taskNames.any { it.substringAfterLast(':') == "bundleRelease" }) {
    throw GradleException("bundleRelease is the Google Play upload; run ./build-play-bundle.sh or pass -Pskymux.play=true")
}

// -Pskymux.abis=arm64-v8a packages one ABI for a faster local loop.
val abis = providers.gradleProperty("skymux.abis").getOrElse("arm64-v8a,x86_64").split(',').map(String::trim)

// The website's APK is often fetched on slow Wi-Fi right before a flight, so it carries only what
// phones run. Emulators use debug builds, and Google Play picks one ABI per device by itself.
val releaseAbis = if (playStoreBuild) abis else listOf("arm64-v8a")

val releaseKeystorePath = System.getenv("ANDROID_KEYSTORE_PATH")?.takeIf { it.isNotBlank() }
val releaseKeystorePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD")?.takeIf { it.isNotBlank() }
val releaseKeyAlias = System.getenv("ANDROID_KEY_ALIAS")?.takeIf { it.isNotBlank() }
val releaseKeyPassword = System.getenv("ANDROID_KEY_PASSWORD")?.takeIf { it.isNotBlank() }

val releaseSigningEnv = listOf(
    "ANDROID_KEYSTORE_PATH" to releaseKeystorePath,
    "ANDROID_KEYSTORE_PASSWORD" to releaseKeystorePassword,
    "ANDROID_KEY_ALIAS" to releaseKeyAlias,
    "ANDROID_KEY_PASSWORD" to releaseKeyPassword,
)
val configuredSigningCount = releaseSigningEnv.count { it.second != null }
if (configuredSigningCount in 1 until releaseSigningEnv.size) {
    val missing = releaseSigningEnv.filter { it.second == null }.map { it.first }
    throw GradleException(
        "Incomplete Android release signing configuration; missing: ${missing.joinToString(", ")}"
    )
}
val hasReleaseSigning = configuredSigningCount == releaseSigningEnv.size

android {
    namespace = "dev.skymux"
    compileSdk = 36
    // Use the NDK that built the Rust engine, instead of downloading AGP's default one.
    providers.environmentVariable("ANDROID_NDK_HOME").orNull?.takeIf { it.isNotBlank() }?.let { ndkHome ->
        ndkPath = ndkHome
        // AGP requires ndkVersion to match the NDK at ndkPath.
        ndkVersion = File(ndkHome, "source.properties").readLines()
            .first { it.startsWith("Pkg.Revision") }
            .substringAfter('=')
            .trim()
    }

    defaultConfig {
        applicationId = "dev.skymux"
        minSdk = 29
        targetSdk = 36
        versionCode = versionMajor.toInt() * 10_000 + versionMinor.toInt() * 100 + versionPatch.toInt()
        versionName = "$versionMajor.$versionMinor.$versionPatch"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        buildConfigField("boolean", "PLAY_STORE", playStoreBuild.toString())

        externalNativeBuild {
            cmake {
                arguments += listOf(
                    "-DANDROID_STL=none",
                    "-DANDROID_SUPPORT_FLEXIBLE_PAGE_SIZES=ON"
                )
            }
        }
    }

    buildFeatures {
        buildConfig = true
    }

    if (hasReleaseSigning) {
        val keystoreFile = file(releaseKeystorePath!!)
        if (!keystoreFile.isFile) {
            throw GradleException("Android release keystore not found at: ${keystoreFile.path}")
        }
        signingConfigs {
            create("release") {
                storeFile = keystoreFile
                storePassword = releaseKeystorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    // Compressed, the website's APK is less than half the size. Android then unpacks the engine at
    // install, so the installed app is larger. Play compresses downloads itself.
    packaging {
        jniLibs.useLegacyPackaging = !playStoreBuild
        dex.useLegacyPackaging = !playStoreBuild
    }

    buildTypes {
        debug {
            ndk.abiFilters += abis
        }
        release {
            ndk.abiFilters += releaseAbis
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            // Lets Play Console symbolicate native crashes; not part of the download.
            ndk.debugSymbolLevel = "SYMBOL_TABLE"
            if (hasReleaseSigning) {
                signingConfig = signingConfigs.getByName("release")
            }
        }
    }

    sourceSets["main"].assets.directories.add(layout.buildDirectory.dir("generated/browser").get().asFile.path)

    externalNativeBuild {
        cmake {
            path = file("src/main/cpp/CMakeLists.txt")
            version = "3.22.1"
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

// The browser screen picks links and holds videos with the same scripts as the desktop extension.
val copyBrowserJs = tasks.register<Copy>("copyBrowserJs") {
    from(rootProject.layout.projectDirectory.dir("../../extension")) { include("links.js", "videos.js") }
    into(layout.buildDirectory.dir("generated/browser"))
}
tasks.named("preBuild") { dependsOn(copyBrowserJs) }

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    // Only for the browser screen.
    implementation("androidx.webkit:webkit:1.18.0")
    testImplementation("junit:junit:4.13.2")
    // Android's own org.json is an empty stub in local unit tests.
    testImplementation("org.json:json:20240303")
    androidTestImplementation("androidx.test:runner:1.6.2")
    androidTestImplementation("androidx.test.ext:junit:1.2.1")
}

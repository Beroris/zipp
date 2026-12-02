//! Builds the Swift half of the app (swift/: every screen, plus Live Activities, notifications
//! and Photos) into a static library and links it in. Only for iOS, and only on a Mac with Xcode.

use std::path::PathBuf;
use std::process::Command;

fn xcrun(args: &[&str]) -> String {
    let out = Command::new("xcrun").args(args).output().expect("xcrun (Xcode's command line tools) runs");
    assert!(out.status.success(), "xcrun {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn main() {
    println!("cargo:rerun-if-changed=swift");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("ios") {
        return;
    }
    let target = std::env::var("TARGET").unwrap_or_default();
    let simulator = target.ends_with("-sim");
    let (sdk, triple, platform) = if simulator { ("iphonesimulator", "arm64-apple-ios17.0-simulator", "iphonesimulator") } else { ("iphoneos", "arm64-apple-ios17.0", "iphoneos") };
    let sdk_path = xcrun(&["--sdk", sdk, "--show-sdk-path"]);
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let lib = out.join("libzippkit.a");
    let release = std::env::var("PROFILE").as_deref() == Ok("release");
    let mut args: Vec<String> =
        ["--sdk", sdk, "swiftc", "-target", triple, "-sdk", &sdk_path, "-swift-version", "5", "-parse-as-library", "-emit-library", "-static", "-module-name", "ZippKit"]
            .iter()
            .map(|s| s.to_string())
            .collect();
    if release {
        args.push("-O".into());
    } else {
        args.push("-Onone".into());
    }
    args.extend(["-o".into(), lib.to_string_lossy().into_owned()]);
    let mut sources: Vec<String> = std::fs::read_dir("swift")
        .expect("swift/ is there")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "swift"))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    sources.sort();
    args.extend(sources);
    let status = Command::new("xcrun").args(&args).status().expect("swiftc runs");
    assert!(status.success(), "the Swift half didn't build");

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=zippkit");
    // Where the Swift runtime and its back-deployment shims are.
    println!("cargo:rustc-link-search=native={sdk_path}/usr/lib/swift");
    let swiftc = xcrun(&["--sdk", sdk, "--find", "swiftc"]);
    let toolchain = PathBuf::from(swiftc).parent().and_then(|p| p.parent()).map(|p| p.join("lib/swift").join(platform));
    if let Some(t) = toolchain {
        println!("cargo:rustc-link-search=native={}", t.display());
    }
    // clang's runtime, for Swift's `#available` checks: rustc links without clang's defaults.
    let resources = xcrun(&["--sdk", sdk, "clang", "-print-resource-dir"]);
    println!("cargo:rustc-link-search=native={resources}/lib/darwin");
    println!("cargo:rustc-link-lib=static={}", if simulator { "clang_rt.iossim" } else { "clang_rt.ios" });
    for f in [
        "SwiftUI",
        "UIKit",
        "Photos",
        "PhotosUI",
        "AVFoundation",
        "ImageIO",
        "CoreImage",
        "CoreText",
        "QuickLook",
        "UserNotifications",
        "UniformTypeIdentifiers",
        "CoreMedia",
        "ActivityKit",
    ] {
        println!("cargo:rustc-link-lib=framework={f}");
    }
}

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    let abi = match std::env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64-v8a",
        "arm" => "armeabi-v7a",
        "x86_64" => "x86_64",
        other => panic!("No Android archive codec for {other}"),
    };
    println!("cargo::rerun-if-env-changed=FUNREAD_ARCHIVE_JNI_DIR");
    let root = std::env::var("FUNREAD_ARCHIVE_JNI_DIR").expect("Android archive codec directory");
    let dir = format!("{root}/{abi}");
    println!("cargo::rerun-if-changed={dir}/libarchive-jni.so");
    println!("cargo::rustc-link-search=native={dir}");
}

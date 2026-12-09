fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "nvidia-cuda")]
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86_64")
        && matches!(
            std::env::var("CARGO_CFG_TARGET_OS").as_deref(),
            Ok("windows" | "linux")
        )
    {
        compile_cuda();
    }
}

#[cfg(feature = "nvidia-cuda")]
fn compile_cuda() {
    use cudarc::nvrtc::{CompileOptions, compile_ptx_with_opts, sys};
    use std::{env, fs, path::PathBuf};

    println!("cargo:rerun-if-changed=src/nvidia_sha256.cu");
    assert!(
        unsafe { sys::is_culib_present() },
        "CUDA NVRTC library is missing. Install CUDA Toolkit 12.4 and add its libraries to the dynamic library search path."
    );
    let ptx = compile_ptx_with_opts(
        include_str!("src/nvidia_sha256.cu"),
        CompileOptions {
            arch: Some("compute_60"),
            name: Some("nvidia_sha256.cu".into()),
            ..Default::default()
        },
    )
    .unwrap_or_else(|error| panic!("CUDA kernel compilation failed: {error}"));
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("nvidia_sha256.ptx");
    fs::write(output, ptx.to_src()).expect("could not write CUDA kernel");
}

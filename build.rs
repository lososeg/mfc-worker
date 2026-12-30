fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    worker_versions();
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

fn worker_versions() {
    use std::env;

    println!("cargo:rerun-if-env-changed=MFC_WORKER_TAG");
    let tag = env::var("MFC_WORKER_TAG").unwrap_or_default();
    let backends = ["cpu", "amd", "nvidia", "metal"];
    let selected = if tag.is_empty() {
        None
    } else {
        let (backend, rest) = tag.split_once('-').expect("missing worker tag platform");
        assert!(backends.contains(&backend), "invalid worker tag backend");
        let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
        let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
        let arch = match arch.as_str() {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            _ => panic!("unsupported worker release architecture"),
        };
        let version = rest
            .strip_prefix(&format!("{os}-{arch}-v"))
            .expect("worker tag does not match the build target");
        assert!(
            version.split('.').count() == 3
                && version.split('.').all(|part| {
                    !part.is_empty()
                        && (part == "0" || !part.starts_with('0'))
                        && part.bytes().all(|byte| byte.is_ascii_digit())
                }),
            "worker tag requires a MAJOR.MINOR.PATCH version"
        );
        Some(backend)
    };
    // A Cargo invocation may build other binaries while testing a single release.
    for backend in backends {
        let label = if Some(backend) == selected {
            &tag
        } else {
            "development"
        };
        let key = backend.to_ascii_uppercase();
        println!("cargo:rustc-env=MFC_{key}_VERSION=MFChain Worker {label}");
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

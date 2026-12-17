// The release publisher reads the build identity from a foreign worker
// without having to execute it. Always use the target, even on cross builds.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=XT_WORKER_PROTOCOL=1");
    for key in ["OS", "ARCH"] {
        let value = std::env::var(format!("CARGO_CFG_TARGET_{key}")).unwrap();
        println!("cargo:rustc-env=XT_WORKER_{key}={value}");
    }
}

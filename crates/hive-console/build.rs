fn main() {
    println!("cargo:rerun-if-changed=resources/test.manifest.rc");
    println!("cargo:rerun-if-changed=resources/test.manifest");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile_for_tests("resources/test.manifest.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("compile Windows test manifest");
    }
}

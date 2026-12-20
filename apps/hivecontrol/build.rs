fn main() {
    println!("cargo:rerun-if-changed=resources/app.rc");
    println!("cargo:rerun-if-changed=resources/app.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=../../Cargo.toml");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
        let numeric = version
            .split(['-', '+'])
            .next()
            .unwrap_or(&version)
            .split('.')
            .map(|part| part.parse::<u16>().unwrap_or(0))
            .collect::<Vec<_>>();
        let part = |index: usize| numeric.get(index).copied().unwrap_or(0);
        let out_dir = std::path::PathBuf::from(
            std::env::var_os("OUT_DIR").expect("Cargo did not provide OUT_DIR"),
        );
        let header = format!(
            "#define HIVE_VERSION_MAJOR {}\r\n#define HIVE_VERSION_MINOR {}\r\n#define HIVE_VERSION_PATCH {}\r\n#define HIVE_VERSION_BUILD {}\r\n#define HIVE_VERSION_STRING \"{}\"\r\n",
            part(0),
            part(1),
            part(2),
            part(3),
            version.replace('\\', "\\\\").replace('"', "\\\"")
        );
        std::fs::write(out_dir.join("hivecontrol_version.h"), header)
            .expect("write generated Windows version header");
        embed_resource::compile(
            "resources/app.rc",
            embed_resource::ParamsIncludeDirs([out_dir]),
        )
        .manifest_optional()
        .expect("compile Windows application resources");
    }
}

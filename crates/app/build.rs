fn main() {
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let resource = "resources/windows/app.rc";
        println!("cargo:rerun-if-changed={resource}");
        println!("cargo:rerun-if-changed=resources/windows/gh-rustop.ico");
        embed_resource::compile(resource, embed_resource::NONE)
            .manifest_required()
            .expect("couldn't embed the gh-rustop icon");
    }
}

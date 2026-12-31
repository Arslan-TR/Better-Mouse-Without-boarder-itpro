fn main() {
    println!("cargo::rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "Better Mouse Without Borders")
            .set("FileDescription", "Better Mouse Without Borders")
            .compile()
            .expect("compile windows resources");
    }
}

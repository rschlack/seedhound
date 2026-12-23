fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico").set("FileDescription", "Seedhound").set("ProductName", "Seedhound");
        if let Err(e) = res.compile() {
            println!("cargo:warning=building without an icon: {e}");
        }
    }
}

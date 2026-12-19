// The stable launcher owns the shell links even when the active release changes.
fn main() {
    #[cfg(windows)]
    {
        let icon = "../localreel-server/assets/localreel.ico";
        println!("cargo:rerun-if-changed={icon}");
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon(icon);
        resource.set("CompanyName", "LocalReel");
        resource.set("ProductName", "LocalReel");
        resource.set("FileDescription", "LocalReel Desktop");
        resource.set("ProductVersion", env!("CARGO_PKG_VERSION"));
        resource
            .compile()
            .expect("compile LocalReel Windows resources");
    }
}

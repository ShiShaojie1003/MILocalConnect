fn main() {
    // Embed the application icon into the executable (explorer/taskbar).
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("FileDescription", "MILocalConnect");
        res.set("ProductName", "MILocalConnect");
        res.set("InternalName", "MILocalConnect");
        res.set("OriginalFilename", "MILocalConnect.exe");
        res.compile().expect("failed to compile Windows resources");
    }
}

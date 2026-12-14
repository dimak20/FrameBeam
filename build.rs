//! Puts the icon and the program name into the exe. Nothing to do for Linux.

fn main() {
    println!("cargo::rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        // Task Manager and the volume mixer show this instead of the file name.
        .set("FileDescription", "FrameBeam")
        .set("ProductName", "FrameBeam")
        .compile()
        .expect("failed to add the icon");
}

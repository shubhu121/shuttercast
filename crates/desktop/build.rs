fn main() {
    println!("cargo:rerun-if-changed=ui/settings_window.slint");
    println!("cargo:rerun-if-changed=ui/audio_page.slint");
    slint_build::compile("ui/app.slint").unwrap();
}

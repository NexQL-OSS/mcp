fn main() {
    println!("cargo:rerun-if-changed=assets/setup/index.html");
    println!("cargo:rerun-if-changed=assets/setup/fonts.css");
}

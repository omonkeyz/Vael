fn main() {
    println!("cargo:rustc-link-arg-cdylib=/DELAYLOAD:vael-probe-delayed.dll");
    println!("cargo:rustc-link-lib=delayimp");
}

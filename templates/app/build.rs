/// `sqlx::migrate!` puts the migrations into the binary, so a new one needs a new build.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}

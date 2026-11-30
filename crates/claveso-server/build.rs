// `sqlx::migrate!` embeds the migrations at compile time but cannot track new files itself.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}

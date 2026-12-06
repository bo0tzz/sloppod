fn main() {
    // `sqlx::migrate!` embeds the migrations at compile time; on stable it only notices a new file through this.
    println!("cargo:rerun-if-changed=migrations");
}

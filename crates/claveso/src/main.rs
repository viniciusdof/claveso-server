//! Application entry point.

#[expect(clippy::print_stdout, reason = "CLI entry point prints greeting")]
fn main() {
    println!("{}", claveso::greet("world"));
}

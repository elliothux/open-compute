//! Test-only workerd stand-in implementing control-fd 3, HTTP probe, and faults (Unix).
//! On Windows, supervisor integration tests run directly against real `workerd.exe`
//! because `unsafe_code = "forbid"` prevents adopting raw inherited handles in a fixture.

#[cfg(unix)]
#[path = "supervisor_fixture_unix.rs"]
mod unix;

#[cfg(unix)]
fn main() {
    unix::main();
}

#[cfg(windows)]
fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("workerd 2026-08-26");
        return;
    }
    eprintln!("Windows supervisor tests run directly against real workerd.exe");
    std::process::exit(2);
}

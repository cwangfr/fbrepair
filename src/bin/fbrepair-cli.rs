fn main() {
    #[cfg(windows)]
    if let Some(finished) = fbrepair::worker::command_line() {
        finished.exit();
    }
    println!("{}", fbrepair::VERSION);
}

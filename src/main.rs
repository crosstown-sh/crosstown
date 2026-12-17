fn main() {
    // SAFETY: capture the credential before any threads or subprocesses start.
    unsafe { crosstown::take_agent_key() };
    crosstown::client();
}

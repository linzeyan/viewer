use std::sync::mpsc;

/// Deeply nested SVG groups recurse in usvg and resvg. Only touched pages use memory.
pub const STACK: usize = 256 << 20;

/// Starts a thread that runs `job` on the newest request. Requests queued behind a newer one
/// are skipped: holding an arrow key only decodes the image the user stops on.
pub fn spawn<T: Send + 'static>(name: &str, job: impl Fn(T) + Send + 'static) -> mpsc::Sender<T> {
    let (tx, rx) = mpsc::channel::<T>();
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(STACK)
        .spawn(move || {
            while let Ok(mut request) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    request = newer;
                }
                job(request);
            }
        })
        .expect("spawn worker thread");
    tx
}

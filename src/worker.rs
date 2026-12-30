use std::sync::mpsc;

/// How many jobs run right now, for tests that wait until all is done.
#[cfg(test)]
pub static RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Deeply nested SVG groups recurse in usvg and resvg. Only touched pages use memory.
pub const STACK: usize = 256 << 20;

/// Starts a thread that runs `job` on requests in order. A request still waiting is dropped when
/// a newer one arrives with the same `key`: holding an arrow key only decodes the image the user
/// stops on, while the other panes of the window still get theirs.
pub fn spawn<T: Send + 'static>(
    name: &str,
    key: fn(&T) -> usize,
    job: impl Fn(T) + Send + 'static,
) -> mpsc::Sender<T> {
    let (tx, rx) = mpsc::channel::<T>();
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(STACK)
        .spawn(move || {
            let mut waiting: Vec<T> = Vec::new();
            while let Ok(request) = rx.recv() {
                waiting.push(request);
                while !waiting.is_empty() {
                    while let Ok(newer) = rx.try_recv() {
                        waiting.retain(|old| key(old) != key(&newer));
                        waiting.push(newer);
                    }
                    #[cfg(test)]
                    RUNNING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    job(waiting.remove(0));
                    #[cfg(test)]
                    RUNNING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        })
        .expect("spawn worker thread");
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_request_replaces_only_older_ones_with_its_key() {
        let (started, has_started) = mpsc::channel();
        let (go_on, wait) = mpsc::channel::<()>();
        let (done, results) = mpsc::channel();
        let requests = spawn(
            "test",
            |r: &(usize, char)| r.0,
            move |request| {
                if request.1 == 'a' {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                }
                done.send(request.1).unwrap();
            },
        );
        requests.send((0, 'a')).unwrap();
        has_started.recv().unwrap();
        for request in [(0, 'b'), (1, 'c'), (0, 'd'), (2, 'e'), (1, 'f')] {
            requests.send(request).unwrap();
        }
        go_on.send(()).unwrap();
        drop(requests);
        assert_eq!(results.iter().collect::<String>(), "adef");
    }
}

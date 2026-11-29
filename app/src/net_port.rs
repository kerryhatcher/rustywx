//! Shared transport for fixed-id HTTP requests.

/// True only for ureq's exact 404 text. ply-engine collapses the status to a
/// string before `PlyNet` sees it, so a looser substring match could misread
/// any URL or body that happens to contain "404".
pub(crate) fn is_http_not_found(error: &str) -> bool {
    error == "http status: 404"
}

#[derive(Clone)]
pub enum NetPoll {
    Pending,
    Done(Result<Vec<u8>, String>),
    Missing,
}

/// A get always cancels the previous entry before starting a fresh request.
pub trait NetPort {
    fn get(&mut self, id: &str, url: &str, headers: &[(&str, &str)]) {
        self.cancel(id);
        self.start_get(id, url, headers);
    }
    fn start_get(&mut self, id: &str, url: &str, headers: &[(&str, &str)]);
    fn poll(&mut self, id: &str) -> NetPoll;
    /// Whether `id` has a finished response. Must not copy the body, so a
    /// caller can wait on several ids without re-cloning completed ones.
    fn is_done(&mut self, id: &str) -> bool;
    fn cancel(&mut self, id: &str);
}

pub struct PlyNet;
impl NetPort for PlyNet {
    fn start_get(&mut self, id: &str, url: &str, headers: &[(&str, &str)]) {
        ply_engine::prelude::net::get(id, url, |mut c| {
            for &(name, value) in headers {
                c = c.header(name, value);
            }
            c
        });
    }
    fn poll(&mut self, id: &str) -> NetPoll {
        match ply_engine::prelude::net::request(id) {
            None => NetPoll::Missing,
            Some(req) => match req.response() {
                None => NetPoll::Pending,
                Some(Ok(resp)) => NetPoll::Done(Ok(resp.bytes().to_vec())),
                Some(Err(e)) => NetPoll::Done(Err(e)),
            },
        }
    }
    fn is_done(&mut self, id: &str) -> bool {
        ply_engine::prelude::net::request(id).is_some_and(|req| req.response().is_some())
    }
    fn cancel(&mut self, id: &str) {
        if let Some(req) = ply_engine::prelude::net::request(id) {
            req.cancel();
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakeNet {
    pub live: std::collections::HashSet<String>,
    pub fired: Vec<(String, String)>,
    pub headers: Vec<Vec<(String, String)>>,
    pub ignored: Vec<String>,
    pub responses: std::collections::HashMap<String, NetPoll>,
    pub cancelled: Vec<String>,
    /// Completed bodies handed out by `poll` (each one is a body copy).
    pub body_copies: usize,
}
#[cfg(test)]
impl FakeNet {
    pub fn evict(&mut self, id: &str) {
        self.live.remove(id);
        self.responses.remove(id);
    }
    pub fn respond(&mut self, id: &str, poll: NetPoll) {
        self.responses.insert(id.to_owned(), poll);
    }
}
#[cfg(test)]
impl NetPort for FakeNet {
    fn start_get(&mut self, id: &str, url: &str, headers: &[(&str, &str)]) {
        if !self.live.insert(id.to_owned()) {
            self.ignored.push(id.to_owned());
            return;
        }
        self.fired.push((id.to_owned(), url.to_owned()));
        self.headers.push(
            headers
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        );
    }
    fn poll(&mut self, id: &str) -> NetPoll {
        if !self.live.contains(id) {
            return NetPoll::Missing;
        }
        let poll = self.responses.get(id).cloned().unwrap_or(NetPoll::Pending);
        if matches!(poll, NetPoll::Done(_)) {
            self.body_copies += 1;
        }
        poll
    }
    fn is_done(&mut self, id: &str) -> bool {
        self.live.contains(id) && matches!(self.responses.get(id), Some(NetPoll::Done(_)))
    }
    fn cancel(&mut self, id: &str) {
        if self.live.remove(id) {
            self.responses.remove(id);
            self.cancelled.push(id.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn get_cancels_cached_response_and_preserves_headers() {
        let mut net = FakeNet::default();
        net.get("borders", "old", &[]);
        net.respond("borders", NetPoll::Done(Ok(b"old".to_vec())));
        net.get("borders", "new", &[("Accept", "application/json")]);
        assert!(matches!(net.poll("borders"), NetPoll::Pending));
        assert_eq!(net.cancelled, ["borders"]);
        assert!(net.ignored.is_empty());
        assert_eq!(
            net.headers[1],
            [("Accept".into(), "application/json".into())]
        );
    }
}

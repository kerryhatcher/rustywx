//! Shared transport for fixed-id HTTP requests.

/// True only for ureq's exact 404 text. ply-engine collapses the status to a
/// string before `PlyNet` sees it, so a looser substring match could misread
/// any URL or body that happens to contain "404".
pub(crate) fn is_http_not_found(error: &str) -> bool {
    error == "http status: 404"
}

/// Poll result. `B` is the body type: owned bytes by default, or a
/// [`NetBody`] that shares the transport's own buffer.
#[derive(Clone)]
pub enum NetPoll<B = Vec<u8>> {
    Pending,
    Done(Result<B, String>),
    Missing,
}

/// Immutable response bytes that move between threads without a copy.
/// Real Ply hands out `Arc<Response>` whose buffer is private and cannot be
/// moved out, so the shared variant holds that `Arc` instead of copying.
pub struct NetBody(BodyRepr);

enum BodyRepr {
    Owned(Vec<u8>),
    Shared(std::sync::Arc<dyn AsRef<[u8]> + Send + Sync>),
}

impl NetBody {
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            BodyRepr::Owned(v) => v,
            BodyRepr::Shared(s) => (**s).as_ref(),
        }
    }
    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }
    pub fn is_empty(&self) -> bool {
        self.as_bytes().is_empty()
    }
}

impl From<Vec<u8>> for NetBody {
    fn from(v: Vec<u8>) -> Self {
        Self(BodyRepr::Owned(v))
    }
}

impl AsRef<[u8]> for NetBody {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

/// Adapter so a Ply response can be held as shared bytes.
struct PlyBody(std::sync::Arc<ply_engine::prelude::net::Response>);
impl AsRef<[u8]> for PlyBody {
    fn as_ref(&self) -> &[u8] {
        self.0.bytes()
    }
}

/// A get always cancels the previous entry before starting a fresh request.
pub trait NetPort {
    fn get(&mut self, id: &str, url: &str, headers: &[(&str, &str)]) {
        self.cancel(id);
        self.start_get(id, url, headers);
    }
    fn start_get(&mut self, id: &str, url: &str, headers: &[(&str, &str)]);
    fn poll(&mut self, id: &str) -> NetPoll;
    /// Like `poll`, but a completed body may share the transport's buffer
    /// instead of being copied. The default wraps the owned copy.
    fn poll_shared(&mut self, id: &str) -> NetPoll<NetBody> {
        match self.poll(id) {
            NetPoll::Pending => NetPoll::Pending,
            NetPoll::Missing => NetPoll::Missing,
            NetPoll::Done(r) => NetPoll::Done(r.map(NetBody::from)),
        }
    }
    /// Whether `id` names a live request (pending or finished). Must not
    /// copy a body.
    fn is_known(&mut self, id: &str) -> bool;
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
    fn poll_shared(&mut self, id: &str) -> NetPoll<NetBody> {
        match ply_engine::prelude::net::request(id) {
            None => NetPoll::Missing,
            Some(req) => match req.response() {
                None => NetPoll::Pending,
                Some(Ok(resp)) => NetPoll::Done(Ok(NetBody(BodyRepr::Shared(
                    std::sync::Arc::new(PlyBody(resp)),
                )))),
                Some(Err(e)) => NetPoll::Done(Err(e)),
            },
        }
    }
    fn is_known(&mut self, id: &str) -> bool {
        ply_engine::prelude::net::request(id).is_some()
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
    fn is_known(&mut self, id: &str) -> bool {
        self.live.contains(id)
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

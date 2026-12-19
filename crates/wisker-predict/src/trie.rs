//! Compressed radix trie in which every node caches the top-K command ids of its
//! subtree. A prefix query walks O(|prefix|) bytes and returns the cached list: no
//! subtree traversal, no sorting, no allocation.
//!
//! Correctness of the cached lists relies on one invariant maintained by the model:
//! scores never decrease (frecency is implemented with an exponentially growing
//! increment instead of decaying old scores). When an id's score grows it is re-offered
//! to every node on its path, which is exactly the set of lists that may contain it.
//! Global rescaling (multiplying every score by the same factor) preserves all orders.
//!
//! Edge labels are not stored: a label is a (command id, offset, length) window into
//! the text of a command that passes through the edge, so the trie adds ~80 bytes per
//! node and nothing per character.

pub const K: usize = 8;
const NONE: u32 = u32::MAX;

pub trait Corpus {
    fn text(&self, id: u32) -> &[u8];
    fn score(&self, id: u32) -> f64;
}

#[derive(Clone, Debug)]
struct Node {
    label_cmd: u32,
    label_off: u32,
    label_len: u32,
    terminal: u32,
    top_len: u8,
    top: [u32; K],
    children: Vec<u32>,
}

impl Node {
    fn root() -> Self {
        Self { label_cmd: 0, label_off: 0, label_len: 0, terminal: NONE, top_len: 0, top: [NONE; K], children: Vec::new() }
    }
}

#[derive(Clone, Debug)]
pub struct RadixTrie {
    nodes: Vec<Node>,
}

impl Default for RadixTrie {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn lcp(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

impl RadixTrie {
    pub fn new() -> Self {
        Self { nodes: vec![Node::root()] }
    }

    pub fn with_capacity(n: usize) -> Self {
        let mut nodes = Vec::with_capacity(n);
        nodes.push(Node::root());
        Self { nodes }
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    fn label<'c, C: Corpus>(&self, node: usize, c: &'c C) -> &'c [u8] {
        let n = &self.nodes[node];
        &c.text(n.label_cmd)[n.label_off as usize..(n.label_off + n.label_len) as usize]
    }

    #[inline]
    fn find_child<C: Corpus>(&self, node: usize, b: u8, c: &C) -> Result<usize, usize> {
        self.nodes[node].children.binary_search_by(|&ch| {
            let n = &self.nodes[ch as usize];
            c.text(n.label_cmd)[n.label_off as usize].cmp(&b)
        })
    }

    #[inline]
    fn offer<C: Corpus>(&mut self, node: usize, id: u32, s: f64, c: &C) {
        let n = &mut self.nodes[node];
        let len = n.top_len as usize;
        let mut i = match n.top[..len].iter().position(|&x| x == id) {
            Some(i) => i,
            None if len < K => {
                n.top[len] = id;
                n.top_len += 1;
                len
            }
            None => {
                if c.score(n.top[K - 1]) >= s {
                    return;
                }
                n.top[K - 1] = id;
                K - 1
            }
        };
        while i > 0 && c.score(n.top[i - 1]) < s {
            n.top.swap(i, i - 1);
            i -= 1;
        }
    }

    /// Insert `id`, or re-rank it after its score increased.
    pub fn upsert<C: Corpus>(&mut self, id: u32, c: &C) {
        let key = c.text(id);
        let s = c.score(id);
        let mut node = 0usize;
        let mut pos = 0usize;
        self.offer(node, id, s, c);
        loop {
            if pos == key.len() {
                self.nodes[node].terminal = id;
                return;
            }
            match self.find_child(node, key[pos], c) {
                Err(ins) => {
                    let leaf = self.nodes.len() as u32;
                    let mut top = [NONE; K];
                    top[0] = id;
                    self.nodes.push(Node {
                        label_cmd: id,
                        label_off: pos as u32,
                        label_len: (key.len() - pos) as u32,
                        terminal: id,
                        top_len: 1,
                        top,
                        children: Vec::new(),
                    });
                    self.nodes[node].children.insert(ins, leaf);
                    return;
                }
                Ok(ci) => {
                    let child = self.nodes[node].children[ci] as usize;
                    let label = self.label(child, c);
                    let common = lcp(label, &key[pos..]);
                    if common < label.len() {
                        // Split the edge: node -> mid(common) -> child(rest).
                        let mid = self.nodes.len();
                        let ch = &self.nodes[child];
                        let mid_node = Node {
                            label_cmd: ch.label_cmd,
                            label_off: ch.label_off,
                            label_len: common as u32,
                            terminal: NONE,
                            top_len: ch.top_len,
                            top: ch.top,
                            children: vec![child as u32],
                        };
                        let ch = &mut self.nodes[child];
                        ch.label_off += common as u32;
                        ch.label_len -= common as u32;
                        self.nodes.push(mid_node);
                        self.nodes[node].children[ci] = mid as u32;
                        node = mid;
                    } else {
                        node = child;
                    }
                    pos += common;
                    self.offer(node, id, s, c);
                }
            }
        }
    }

    /// Best (up to K) ids whose text starts with `prefix`, highest score first.
    pub fn top<C: Corpus>(&self, prefix: &[u8], c: &C) -> &[u32] {
        let mut node = 0usize;
        let mut pos = 0usize;
        loop {
            if pos == prefix.len() {
                let n = &self.nodes[node];
                return &n.top[..n.top_len as usize];
            }
            let Ok(ci) = self.find_child(node, prefix[pos], c) else { return &[] };
            let child = self.nodes[node].children[ci] as usize;
            let label = self.label(child, c);
            let rem = &prefix[pos..];
            let l = lcp(label, rem);
            if l == rem.len() {
                let n = &self.nodes[child];
                return &n.top[..n.top_len as usize];
            }
            if l < label.len() {
                return &[];
            }
            node = child;
            pos += l;
        }
    }

    /// Is `id`'s exact text present as a terminal?
    pub fn contains<C: Corpus>(&self, text: &[u8], c: &C) -> Option<u32> {
        let mut node = 0usize;
        let mut pos = 0usize;
        loop {
            if pos == text.len() {
                let t = self.nodes[node].terminal;
                return (t != NONE).then_some(t);
            }
            let Ok(ci) = self.find_child(node, text[pos], c) else { return None };
            let child = self.nodes[node].children[ci] as usize;
            let label = self.label(child, c);
            if !text[pos..].starts_with(label) {
                return None;
            }
            node = child;
            pos += label.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct V(Vec<(String, f64)>);
    impl Corpus for V {
        fn text(&self, id: u32) -> &[u8] {
            self.0[id as usize].0.as_bytes()
        }
        fn score(&self, id: u32) -> f64 {
            self.0[id as usize].1
        }
    }

    fn brute(v: &V, prefix: &str) -> Vec<u32> {
        let mut ids: Vec<u32> = (0..v.0.len() as u32).filter(|&i| v.0[i as usize].0.starts_with(prefix)).collect();
        ids.sort_by(|a, b| v.score(*b).partial_cmp(&v.score(*a)).unwrap().then(a.cmp(b)));
        ids.truncate(K);
        ids
    }

    #[test]
    fn matches_brute_force_under_random_updates() {
        // Deterministic pseudo-random workload over a shared-prefix vocabulary.
        let words = ["git", "status", "commit", "-m", "push", "cargo", "build", "test", "run", "--release", "x", "", "a b"];
        let mut v = V(Vec::new());
        let mut trie = RadixTrie::new();
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..3000 {
            let r = rnd();
            if v.0.len() < 300 && (r % 3 == 0 || v.0.is_empty()) {
                let n = 1 + (rnd() % 4) as usize;
                let text: Vec<&str> = (0..n).map(|_| words[(rnd() % words.len() as u64) as usize]).collect();
                let text = text.join(" ");
                if v.0.iter().any(|(t, _)| *t == text) {
                    continue;
                }
                v.0.push((text, 1.0 + (rnd() % 100) as f64 / 10.0));
                trie.upsert(v.0.len() as u32 - 1, &v);
            } else {
                // Monotone score increase for an existing id.
                let id = (rnd() % v.0.len() as u64) as u32;
                v.0[id as usize].1 += (rnd() % 50) as f64 / 7.0 + round as f64 * 1e-3;
                trie.upsert(id, &v);
            }
        }
        let prefixes = ["", "g", "git", "git ", "git s", "cargo b", "c", "x", "a b", "zzz", "-m", " "];
        for p in prefixes {
            let got: Vec<u32> = trie.top(p.as_bytes(), &v).to_vec();
            let want = brute(&v, p);
            let got_scores: Vec<f64> = got.iter().map(|&i| v.score(i)).collect();
            let want_scores: Vec<f64> = want.iter().map(|&i| v.score(i)).collect();
            assert_eq!(got_scores, want_scores, "prefix {p:?}");
            for &i in &got {
                assert!(v.0[i as usize].0.starts_with(p));
            }
        }
        for (i, (t, _)) in v.0.iter().enumerate() {
            assert_eq!(trie.contains(t.as_bytes(), &v), Some(i as u32));
        }
    }
}

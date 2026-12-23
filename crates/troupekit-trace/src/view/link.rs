use std::collections::HashMap;

/// Bytes counted for each node whose parent has not been read yet.
const LATE_BYTES: u64 = 40;

/// Finds each node's parent, whether its line comes before or after the
/// child's. A span id is unique within its trace only.
#[derive(Clone, Debug, Default)]
pub(super) struct Links {
    traces: HashMap<String, u32>,
    spans: HashMap<(u32, u64), usize>,
    up: Vec<Option<usize>>,
    late: Vec<(usize, (u32, u64))>,
}

impl Links {
    /// Returns the node index of span `span` of `trace`, if read.
    pub(super) fn span(&self, trace: &str, span: u64) -> Option<usize> {
        let &trace = self.traces.get(trace)?;
        self.spans.get(&(trace, span)).copied()
    }

    /// Takes the next node, naming it as a span unless `span` is `None`,
    /// and returns the bytes kept for it.
    pub(super) fn add(&mut self, trace: &str, span: Option<u64>, parent: u64) -> u64 {
        let index = self.up.len();
        let mut kept = 0;
        let id = match self.traces.get(trace) {
            Some(&id) => id,
            None => {
                let id = u32::try_from(self.traces.len()).unwrap_or(u32::MAX);
                self.traces.insert(trace.to_owned(), id);
                kept += trace.len() as u64;
                id
            }
        };
        let up = self
            .spans
            .get(&(id, parent))
            .copied()
            .filter(|_| parent != 0);
        if up.is_none() && parent != 0 {
            self.late.push((index, (id, parent)));
            kept += LATE_BYTES;
        }
        self.up.push(up);
        if let Some(span) = span {
            self.spans.insert((id, span), index);
        }
        kept
    }

    /// Returns each node's parent index. A link to a later parent that
    /// would close a loop is left out, in file order.
    pub(super) fn finish(&mut self) -> Vec<Option<usize>> {
        let mut up = std::mem::take(&mut self.up);
        let late = std::mem::take(&mut self.late);
        if late.is_empty() {
            return up;
        }
        let mut top: Vec<usize> = (0..up.len()).collect();
        for (index, parent) in up.iter().enumerate() {
            if let Some(parent) = *parent {
                assert!(parent < index, "linked at once only to an earlier span");
                top[index] = top[parent];
            }
        }
        for (child, key) in late {
            let Some(&parent) = self.spans.get(&key) else {
                continue;
            };
            let above = find(&mut top, parent);
            if above != child {
                top[child] = above;
                up[child] = Some(parent);
            }
        }
        up
    }
}

/// Returns the topmost node over `node`, halving the path walked.
fn find(top: &mut [usize], mut node: usize) -> usize {
    while top[node] != node {
        top[node] = top[top[node]];
        node = top[node];
    }
    node
}

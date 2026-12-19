//! Shared reverse-dependency traversal for `why` and `uses`.

use anyhow::Result;
use std::collections::{HashMap, HashSet, VecDeque};

/// One formula discovered while walking reverse dependencies.
pub(crate) struct Discovered<T> {
    pub name: String,
    pub parent: Option<String>,
    /// Payload attached to the edge that discovered this node, such as the
    /// dependency type.
    pub edge: T,
}

/// Breadth-first walk from `start` over reverse dependencies.
///
/// `neighbors` returns the direct dependents of a formula, paired with the edge
/// payload. Every formula is visited at most once, so converging DAG branches
/// cannot enumerate duplicate paths; the `parent` links form a BFS tree used to
/// reconstruct shortest paths.
///
/// `should_expand` decides whether a newly discovered node may be expanded.
/// `why --no-all` stops expanding requested packages so a requested package's
/// own dependents are not reported as separate root causes.
pub(crate) fn reverse_dep_bfs<T, F, S>(
    start: &str,
    mut neighbors: F,
    mut should_expand: S,
) -> Result<Vec<Discovered<T>>>
where
    F: FnMut(&str) -> Result<Vec<(String, T)>>,
    S: FnMut(&str) -> bool,
{
    let mut visited = HashSet::new();
    visited.insert(start.to_string());

    let mut queue = VecDeque::new();
    queue.push_back(start.to_string());

    let mut discovered = Vec::new();
    while let Some(current) = queue.pop_front() {
        for (dependent, edge) in neighbors(&current)? {
            if visited.insert(dependent.clone()) {
                let expand = should_expand(&dependent);
                discovered.push(Discovered {
                    name: dependent.clone(),
                    parent: Some(current.clone()),
                    edge,
                });
                if expand {
                    queue.push_back(dependent);
                }
            }
        }
    }

    Ok(discovered)
}

/// Reconstruct the path from `start` to `name` from BFS parent links.
pub(crate) fn path_to(
    start: &str,
    name: &str,
    parents: &HashMap<String, Option<String>>,
) -> Option<Vec<String>> {
    let mut path = vec![name.to_string()];
    let mut current = name.to_string();

    while current != start {
        let parent = parents.get(&current)?.clone()?;
        path.push(parent.clone());
        current = parent;
    }

    path.reverse();
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &str)]) -> HashMap<String, Vec<(String, ())>> {
        let mut map: HashMap<String, Vec<(String, ())>> = HashMap::new();
        for (from, to) in edges {
            map.entry((*from).to_string())
                .or_default()
                .push(((*to).to_string(), ()));
        }
        map
    }

    #[test]
    fn visits_each_node_once_in_breadth_first_order() {
        // a <- b <- d and a <- c <- d: d is only reached once.
        let graph = graph(&[("a", "b"), ("a", "c"), ("b", "d"), ("c", "d")]);
        let discovered = reverse_dep_bfs(
            "a",
            |name| Ok(graph.get(name).cloned().unwrap_or_default()),
            |_| true,
        )
        .unwrap();

        let names: Vec<&str> = discovered.iter().map(|node| node.name.as_str()).collect();
        assert_eq!(names, ["b", "c", "d"]);
        assert_eq!(discovered[2].parent.as_deref(), Some("b"));
    }

    #[test]
    fn should_expand_stops_expansion_but_keeps_discovery() {
        let graph = graph(&[("a", "b"), ("b", "c")]);
        let discovered = reverse_dep_bfs(
            "a",
            |name| Ok(graph.get(name).cloned().unwrap_or_default()),
            |name| name != "b",
        )
        .unwrap();

        let names: Vec<&str> = discovered.iter().map(|node| node.name.as_str()).collect();
        assert_eq!(names, ["b"]);
    }

    #[test]
    fn path_to_follows_parent_links() {
        let parents = HashMap::from([
            ("b".to_string(), Some("a".to_string())),
            ("c".to_string(), Some("b".to_string())),
        ]);
        assert_eq!(path_to("a", "c", &parents).unwrap(), ["a", "b", "c"]);
        assert!(path_to("a", "missing", &parents).is_none());
    }
}

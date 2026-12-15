//! Bounded, fail-open traversal for optional hierarchical render proxies.

use super::visibility::{Aabb, outside_frustum};
use std::collections::HashSet;

const MAX_WORK: usize = 8192;
const MAX_DEPTH: usize = 48;

/// Child lists marked complete must represent the entire original subtree.
#[derive(Clone, Copy, Debug)]
pub enum Children<'a> {
    Leaf,
    Complete(&'a [usize]),
    Incomplete,
}

/// A proxy can replace a subtree only when the producer certifies coverage.
#[derive(Clone, Copy, Debug)]
pub struct Proxy {
    pub covers_subtree: bool,
    /// Upper bound in pixels at the supplied view, not an average.
    pub projected_error: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Node<'a> {
    /// Bounds certified to enclose every detail and proxy representation.
    /// None means a frustum test cannot reject this subtree.
    pub subtree_bounds: Option<Aabb>,
    pub children: Children<'a>,
    pub proxy: Option<Proxy>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Draw {
    Detail(usize),
    Proxy(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    Selected(Vec<Draw>),
    /// Keep the original unculled representation. Never publish a partial list.
    FullDetailFallback,
}

/// A missing camera defeats culling, not the baseline renderer. Invalid topology,
/// incomplete traversal, and exhausted work also leave the baseline unchanged.
#[must_use]
pub fn plan(
    nodes: &[Node<'_>],
    root: usize,
    planes: Option<&[[f64; 4]; 6]>,
    pixel_tolerance: f64,
    budget: usize,
) -> Plan {
    let Some(planes) = planes else {
        return Plan::FullDetailFallback;
    };
    if !pixel_tolerance.is_finite()
        || pixel_tolerance < 0.0
        || root >= nodes.len()
        || planes.iter().any(|plane| {
            plane.iter().any(|n| !n.is_finite()) || plane[..3].iter().all(|&n| n == 0.0)
        })
    {
        return Plan::FullDetailFallback;
    }
    let mut remaining = budget.min(MAX_WORK);
    let mut pending = vec![(root, 0)];
    let mut queued = HashSet::from([root]);
    let mut draw = Vec::new();

    while let Some((id, depth)) = pending.pop() {
        if remaining == 0 || depth > MAX_DEPTH {
            return Plan::FullDetailFallback;
        }
        remaining -= 1;
        let node = nodes[id];
        if node
            .subtree_bounds
            .is_some_and(|bounds| outside_frustum(bounds, planes))
        {
            continue;
        }
        if node.proxy.is_some_and(|proxy| {
            proxy.covers_subtree
                && proxy.projected_error.is_finite()
                && (0.0..=pixel_tolerance).contains(&proxy.projected_error)
        }) {
            draw.push(Draw::Proxy(id));
            continue;
        }
        match node.children {
            Children::Leaf => draw.push(Draw::Detail(id)),
            Children::Complete(children) if !children.is_empty() => {
                // Check before reading or enqueuing any children; already-pending
                // work cannot fit either if this bound fails.
                if children.len() > remaining.saturating_sub(pending.len()) {
                    return Plan::FullDetailFallback;
                }
                for &child in children.iter().rev() {
                    if child >= nodes.len() || !queued.insert(child) {
                        return Plan::FullDetailFallback;
                    }
                    pending.push((child, depth + 1));
                }
            }
            Children::Complete(_) | Children::Incomplete => return Plan::FullDetailFallback,
        }
    }
    Plan::Selected(draw)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAINS: [[f64; 4]; 6] = [[1.0, 0.0, 0.0, 0.0]; 6];

    fn leaf() -> Node<'static> {
        Node {
            subtree_bounds: None,
            children: Children::Leaf,
            proxy: None,
        }
    }

    #[test]
    fn parent_proxy_replaces_all_children_only_with_valid_error_and_coverage() {
        let mut nodes = [
            Node {
                children: Children::Complete(&[1, 2]),
                proxy: Some(Proxy {
                    covers_subtree: true,
                    projected_error: 1.0,
                }),
                ..leaf()
            },
            leaf(),
            leaf(),
        ];
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 1.0, 3),
            Plan::Selected(vec![Draw::Proxy(0)])
        );
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 0.5, 3),
            Plan::Selected(vec![Draw::Detail(1), Draw::Detail(2)])
        );
        nodes[0].proxy = Some(Proxy {
            covers_subtree: false,
            projected_error: 0.0,
        });
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 1.0, 3),
            Plan::Selected(vec![Draw::Detail(1), Draw::Detail(2)])
        );
    }

    #[test]
    fn known_whole_subtree_outside_culls_but_unknown_bounds_do_not() {
        let outside = Aabb::new([-3.0; 3], [-1.0; 3]);
        let nodes = [
            Node {
                children: Children::Complete(&[1, 2]),
                ..leaf()
            },
            Node {
                subtree_bounds: outside,
                ..leaf()
            },
            leaf(),
        ];
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 1.0, 3),
            Plan::Selected(vec![Draw::Detail(2)])
        );
        assert_eq!(plan(&nodes, 0, None, 1.0, 3), Plan::FullDetailFallback);
    }

    #[test]
    fn invalid_camera_cannot_publish_a_proxy() {
        let nodes = [Node {
            proxy: Some(Proxy {
                covers_subtree: true,
                projected_error: 0.0,
            }),
            ..leaf()
        }];
        let mut invalid = PLAINS;
        invalid[2][0] = f64::NAN;
        assert_eq!(
            plan(&nodes, 0, Some(&invalid), 1.0, 1),
            Plan::FullDetailFallback
        );
    }

    #[test]
    fn budget_invalid_graph_and_missing_children_never_publish_partial_plan() {
        let mut nodes = [
            Node {
                children: Children::Complete(&[1, 2]),
                ..leaf()
            },
            leaf(),
            leaf(),
        ];
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 1.0, 2),
            Plan::FullDetailFallback
        );
        nodes[2].children = Children::Incomplete;
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 1.0, 3),
            Plan::FullDetailFallback
        );
        nodes[2].children = Children::Complete(&[0]);
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 1.0, 4),
            Plan::FullDetailFallback
        );
        nodes[2].children = Children::Complete(&[9]);
        assert_eq!(
            plan(&nodes, 0, Some(&PLAINS), 1.0, 4),
            Plan::FullDetailFallback
        );
    }
}

/// A node's place in a [`Tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub(super) usize);

#[derive(Debug, Clone)]
struct Slot<T> {
    value: T,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
}

/// A rooted tree whose children keep the order they were added in.
///
/// Two trees are equal when their shapes and values are, whatever order the
/// nodes were stored in.
#[derive(Debug, Clone)]
pub struct Tree<T> {
    slots: Vec<Slot<T>>,
}

impl<T> Tree<T> {
    pub fn new(root: T) -> Self {
        Self {
            slots: vec![Slot {
                value: root,
                parent: None,
                children: Vec::new(),
            }],
        }
    }

    pub fn root(&self) -> NodeId {
        NodeId(0)
    }

    pub fn get(&self, id: NodeId) -> &T {
        &self.slots[id.0].value
    }

    pub(crate) fn get_mut(&mut self, id: NodeId) -> &mut T {
        &mut self.slots[id.0].value
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.slots[id.0].parent
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        &self.slots[id.0].children
    }

    /// The number of nodes, the root included; never zero.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Always `false`: a tree has its root.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// How many edges `id` is below the root.
    pub fn depth(&self, id: NodeId) -> usize {
        std::iter::successors(self.parent(id), |p| self.parent(*p)).count()
    }

    /// Add `value` as `parent`'s last child.
    pub fn push(&mut self, parent: NodeId, value: T) -> NodeId {
        let id = NodeId(self.slots.len());
        self.slots.push(Slot {
            value,
            parent: Some(parent),
            children: Vec::new(),
        });
        self.slots[parent.0].children.push(id);
        id
    }

    /// Move `id`, with its subtree, to be `parent`'s last child.
    pub(super) fn move_under(&mut self, id: NodeId, parent: NodeId) {
        if let Some(old) = self.slots[id.0].parent {
            self.slots[old.0].children.retain(|c| *c != id);
        }
        self.slots[id.0].parent = Some(parent);
        self.slots[parent.0].children.push(id);
    }

    /// Every node, parents before children, siblings in order.
    pub fn preorder(&self) -> Vec<NodeId> {
        let mut order = Vec::with_capacity(self.slots.len());
        let mut stack = vec![self.root()];
        while let Some(id) = stack.pop() {
            order.push(id);
            stack.extend(self.children(id).iter().rev());
        }
        order
    }

    fn same_subtree(&self, id: NodeId, other: &Self, other_id: NodeId) -> bool
    where
        T: PartialEq,
    {
        let (mine, theirs) = (self.children(id), other.children(other_id));
        self.get(id) == other.get(other_id)
            && mine.len() == theirs.len()
            && mine
                .iter()
                .zip(theirs)
                .all(|(a, b)| self.same_subtree(*a, other, *b))
    }
}

impl<T: PartialEq> PartialEq for Tree<T> {
    fn eq(&self, other: &Self) -> bool {
        self.same_subtree(self.root(), other, other.root())
    }
}

//! An editable device tree: parse a blob into owned nodes, change properties and nodes, write a
//! new version 17 blob. Used by the UEFI loader to add `/chosen` entries, a `simple-framebuffer`
//! node and memory reservations to the firmware's tree; tests use it to build blobs.
//!
//! Parsing is total (hostile input gives an error, never a panic) and bounded: nesting deeper
//! than [`MAX_DEPTH`] is refused, and every allocation is proportional to the input size.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{
    DtbError, FDT_BEGIN_NODE, FDT_END, FDT_END_NODE, FDT_MAGIC, FDT_NOP, FDT_PROP, Fdt,
    HEADER_SIZE, MAX_DEPTH, be32, cstr, name_matches,
};

/// One node: name (with unit address), properties in order, children in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeNode {
    pub name: String,
    pub props: Vec<(String, Vec<u8>)>,
    pub children: Vec<TreeNode>,
}

/// A whole device tree: memory reservation block, boot CPU and the root node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    /// `/memreserve/` entries `(address, size)`.
    pub reservations: Vec<(u64, u64)>,
    pub boot_cpuid: u32,
    pub root: TreeNode,
}

/// Big-endian bytes of `cells`.
pub fn cells(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|c| c.to_be_bytes()).collect()
}

/// A `reg` value for `#address-cells = ac`, `#size-cells = sc` (1 or 2 each; a value that does
/// not fit its cells is truncated to the low bits, as the format allows no better).
pub fn reg(ac: u32, sc: u32, ranges: &[(u64, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ranges.len() * 4 * (ac + sc) as usize);
    let mut put = |v: u64, n: u32| {
        if n == 2 {
            out.extend_from_slice(&v.to_be_bytes());
        } else if n == 1 {
            out.extend_from_slice(&(v as u32).to_be_bytes());
        }
    };
    for &(a, s) in ranges {
        put(a, ac);
        put(s, sc);
    }
    out
}

impl TreeNode {
    pub fn new(name: &str) -> TreeNode {
        TreeNode {
            name: String::from(name),
            ..TreeNode::default()
        }
    }

    pub fn prop(&self, name: &str) -> Option<&[u8]> {
        self.props
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_slice())
    }

    pub fn prop_u32(&self, name: &str) -> Option<u32> {
        be32(self.prop(name)?, 0)
    }

    /// Sets (replaces or appends) a property.
    pub fn set_prop(&mut self, name: &str, value: &[u8]) {
        match self.props.iter_mut().find(|(n, _)| n == name) {
            Some((_, v)) => {
                v.clear();
                v.extend_from_slice(value);
            }
            None => self.props.push((String::from(name), value.to_vec())),
        }
    }

    pub fn set_u32(&mut self, name: &str, v: u32) {
        self.set_prop(name, &v.to_be_bytes());
    }

    pub fn set_u64(&mut self, name: &str, v: u64) {
        self.set_prop(name, &v.to_be_bytes());
    }

    /// A string property (NUL-terminated).
    pub fn set_str(&mut self, name: &str, s: &str) {
        let mut v = Vec::with_capacity(s.len() + 1);
        v.extend_from_slice(s.as_bytes());
        v.push(0);
        self.set_prop(name, &v);
    }

    /// Removes a property; true if it existed.
    pub fn remove_prop(&mut self, name: &str) -> bool {
        let n = self.props.len();
        self.props.retain(|(p, _)| p != name);
        self.props.len() != n
    }

    /// `#address-cells`/`#size-cells` this node declares for its children (defaults 2/1).
    pub fn child_cells(&self) -> (u32, u32) {
        (
            self.prop_u32("#address-cells").unwrap_or(2),
            self.prop_u32("#size-cells").unwrap_or(1),
        )
    }

    /// Direct child by name (a name without `@unit` matches any unit address).
    pub fn child(&self, comp: &str) -> Option<&TreeNode> {
        self.children.iter().find(|c| name_matches(&c.name, comp))
    }

    pub fn child_mut(&mut self, comp: &str) -> Option<&mut TreeNode> {
        self.children
            .iter_mut()
            .find(|c| name_matches(&c.name, comp))
    }

    /// The child named exactly `name`, created (appended) if missing.
    pub fn child_or_insert(&mut self, name: &str) -> &mut TreeNode {
        let i = match self.children.iter().position(|c| c.name == name) {
            Some(i) => i,
            None => {
                self.children.push(TreeNode::new(name));
                self.children.len() - 1
            }
        };
        &mut self.children[i]
    }

    /// Removes the direct children matching `comp`; returns how many.
    pub fn remove_children(&mut self, comp: &str) -> usize {
        let n = self.children.len();
        self.children.retain(|c| !name_matches(&c.name, comp));
        n - self.children.len()
    }

    pub fn is_compatible(&self, compat: &str) -> bool {
        self.prop("compatible").is_some_and(|v| {
            v.split(|&c| c == 0)
                .any(|s| !s.is_empty() && s == compat.as_bytes())
        })
    }
}

impl Tree {
    /// An empty tree: a root with `#address-cells = 2`, `#size-cells = 2`.
    pub fn new() -> Tree {
        let mut root = TreeNode::new("");
        root.set_u32("#address-cells", 2);
        root.set_u32("#size-cells", 2);
        Tree {
            reservations: Vec::new(),
            boot_cpuid: 0,
            root,
        }
    }

    /// Parses a blob (which may be followed by unrelated bytes).
    pub fn from_blob(data: &[u8]) -> Result<Tree, DtbError> {
        Self::from_fdt(&Fdt::new(data)?)
    }

    pub fn from_fdt(fdt: &Fdt<'_>) -> Result<Tree, DtbError> {
        let mut reservations = Vec::new();
        for r in fdt.mem_reservations() {
            // A reservation block without terminator runs into the struct block: give up
            // rather than read garbage as reservations forever.
            if reservations.len() > fdt.total_size() / 16 {
                return Err(DtbError::BadStructure);
            }
            reservations.push(r);
        }
        let st = fdt.st();
        let strings = &fdt.data[fdt.strings.0..fdt.strings.1];
        let mut stack: Vec<TreeNode> = Vec::new();
        let mut root = None;
        let mut pos = 0usize;
        loop {
            let tok = be32(st, pos).ok_or(DtbError::Truncated)?;
            pos += 4;
            match tok {
                FDT_NOP => {}
                FDT_BEGIN_NODE => {
                    if root.is_some() {
                        return Err(DtbError::BadStructure);
                    }
                    if stack.len() >= MAX_DEPTH {
                        return Err(DtbError::TooDeep);
                    }
                    let name = cstr(st, pos).ok_or(DtbError::BadStructure)?;
                    pos = (pos + name.len() + 1 + 3) & !3;
                    stack.push(TreeNode::new(name));
                }
                FDT_PROP => {
                    let len = be32(st, pos).ok_or(DtbError::Truncated)? as usize;
                    let nameoff = be32(st, pos + 4).ok_or(DtbError::Truncated)? as usize;
                    let start = pos + 8;
                    let end = start.checked_add(len).ok_or(DtbError::Truncated)?;
                    let value = st.get(start..end).ok_or(DtbError::Truncated)?;
                    let name = cstr(strings, nameoff).ok_or(DtbError::BadStructure)?;
                    pos = (end + 3) & !3;
                    let node = stack.last_mut().ok_or(DtbError::BadStructure)?;
                    node.props.push((String::from(name), value.to_vec()));
                }
                FDT_END_NODE => {
                    let node = stack.pop().ok_or(DtbError::BadStructure)?;
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(node),
                        None => root = Some(node),
                    }
                }
                FDT_END => break,
                _ => return Err(DtbError::BadStructure),
            }
        }
        if !stack.is_empty() {
            return Err(DtbError::BadStructure);
        }
        Ok(Tree {
            reservations,
            boot_cpuid: fdt.boot_cpuid(),
            root: root.ok_or(DtbError::BadStructure)?,
        })
    }

    /// Node by absolute path (`/chosen`, `/soc/uart`); components without `@unit` match any.
    pub fn node(&self, path: &str) -> Option<&TreeNode> {
        let mut n = &self.root;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            n = n.child(comp)?;
        }
        Some(n)
    }

    pub fn node_mut(&mut self, path: &str) -> Option<&mut TreeNode> {
        let mut n = &mut self.root;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            n = n.child_mut(comp)?;
        }
        Some(n)
    }

    /// Node by path, creating missing components (with exactly the names given).
    pub fn ensure(&mut self, path: &str) -> &mut TreeNode {
        let mut n = &mut self.root;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let i = match n.children.iter().position(|c| name_matches(&c.name, comp)) {
                Some(i) => i,
                None => {
                    n.children.push(TreeNode::new(comp));
                    n.children.len() - 1
                }
            };
            n = &mut n.children[i];
        }
        n
    }

    /// Serialises to a version 17 blob.
    pub fn to_blob(&self) -> Vec<u8> {
        let mut st: Vec<u8> = Vec::new();
        let mut strings: Vec<u8> = Vec::new();
        let mut names: Vec<(usize, usize)> = Vec::new(); // (offset, len) of unique names
        write_node(&self.root, &mut st, &mut strings, &mut names);
        st.extend_from_slice(&FDT_END.to_be_bytes());

        let rsv_off = HEADER_SIZE.next_multiple_of(8);
        let rsv_len = (self.reservations.len() + 1) * 16;
        let st_off = rsv_off + rsv_len;
        let str_off = st_off + st.len();
        let total = str_off + strings.len();
        let mut out = Vec::with_capacity(total);
        for v in [
            FDT_MAGIC,
            total as u32,
            st_off as u32,
            str_off as u32,
            rsv_off as u32,
            17,
            16,
            self.boot_cpuid,
            strings.len() as u32,
            st.len() as u32,
        ] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.resize(rsv_off, 0);
        for &(a, s) in &self.reservations {
            out.extend_from_slice(&a.to_be_bytes());
            out.extend_from_slice(&s.to_be_bytes());
        }
        out.extend_from_slice(&[0; 16]);
        out.extend_from_slice(&st);
        out.extend_from_slice(&strings);
        out
    }
}

fn pad4(v: &mut Vec<u8>) {
    while !v.len().is_multiple_of(4) {
        v.push(0);
    }
}

fn string_off(name: &str, strings: &mut Vec<u8>, names: &mut Vec<(usize, usize)>) -> u32 {
    let b = name.as_bytes();
    if let Some(&(off, _)) = names
        .iter()
        .find(|&&(o, l)| l == b.len() && &strings[o..o + l] == b)
    {
        return off as u32;
    }
    let off = strings.len();
    strings.extend_from_slice(b);
    strings.push(0);
    names.push((off, b.len()));
    off as u32
}

fn write_node(
    n: &TreeNode,
    st: &mut Vec<u8>,
    strings: &mut Vec<u8>,
    names: &mut Vec<(usize, usize)>,
) {
    st.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
    st.extend_from_slice(n.name.as_bytes());
    st.push(0);
    pad4(st);
    for (name, value) in &n.props {
        st.extend_from_slice(&FDT_PROP.to_be_bytes());
        st.extend_from_slice(&(value.len() as u32).to_be_bytes());
        let off = string_off(name, strings, names);
        st.extend_from_slice(&off.to_be_bytes());
        st.extend_from_slice(value);
        pad4(st);
    }
    for c in &n.children {
        write_node(c, st, strings, names);
    }
    st.extend_from_slice(&FDT_END_NODE.to_be_bytes());
}

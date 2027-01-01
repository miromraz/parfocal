//! Reader for the tuning files of Qualcomm's camera stack, "QTI Chromatix Header" with parser V1.4.0.
//! Every size and offset is checked, and the work for one file is limited.

use std::{cell::Cell, collections::HashMap};

pub type Result<T> = std::result::Result<T, String>;

pub const FILE_LIMIT: usize = 16 << 20;
/// Records and values that the exports of one file may read. The largest tuning known needs half a million.
const WORK_LIMIT: usize = 4 << 20;

/// What a use case asks for, by level: sensor mode, use case, first and second feature, scene, effect.
pub type Selectors = [u32; 6];

struct Symbol<'a> {
    name: &'a str,
    module: bool,
    data: &'a [u8],
}

struct Node {
    id: u64,
    kind: u32,
    value: u32,
    parent: u64,
}

pub struct Blob<'a> {
    symbols: HashMap<u64, Symbol<'a>>,
    modules: HashMap<(&'a str, u64), Record<'a>>,
    nodes: Vec<Node>,
    by_id: HashMap<u64, usize>,
    children: HashMap<u64, Vec<usize>>,
    work: Cell<usize>,
}

/// One record. Scalars take slots of 8 bytes, arrays are packed.
#[derive(Clone, Copy)]
pub struct Record<'a>(pub &'a [u8]);

pub fn bytes<const N: usize>(data: &[u8], at: usize) -> Result<[u8; N]> {
    let end = at.checked_add(N).ok_or("an offset is too large")?;
    Ok(data.get(at..end).ok_or("a field is outside its record")?.try_into().expect("N bytes"))
}

pub fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    bytes(data, at).map(u32::from_le_bytes)
}

pub fn u64_at(data: &[u8], at: usize) -> Result<u64> {
    bytes(data, at).map(u64::from_le_bytes)
}

pub fn f32_at(data: &[u8], at: usize) -> Result<f32> {
    let value = f32::from_bits(u32_at(data, at)?);
    value.is_finite().then_some(value).ok_or_else(|| "a value is not a number".into())
}

fn section(data: &[u8], at: u64, size: u64) -> Result<&[u8]> {
    let part = || data.get(usize::try_from(at).ok()?..usize::try_from(at.checked_add(size)?).ok()?);
    part().ok_or_else(|| "a part lies outside the file".into())
}

pub fn text(data: &[u8]) -> Result<&str> {
    let end = data.iter().position(|b| *b == 0).ok_or("a name has no end")?;
    std::str::from_utf8(&data[..end]).ok().filter(|s| s.is_ascii()).ok_or_else(|| "a name is damaged".into())
}

impl Record<'_> {
    pub fn u(&self, slot: usize) -> Result<u64> {
        u64_at(self.0, slot * 8)
    }

    pub fn f(&self, slot: usize) -> Result<f32> {
        match u32_at(self.0, slot * 8 + 4)? {
            0 => f32_at(self.0, slot * 8),
            _ => Err("a value has no padding behind it".into()),
        }
    }

    pub fn floats(&self, at: usize, count: usize) -> Result<Vec<f32>> {
        (0..count).map(|i| f32_at(self.0, at + 4 * i)).collect()
    }

    pub fn slots(&self, slots: std::ops::Range<usize>) -> Result<Vec<f32>> {
        slots.map(|i| self.f(i)).collect()
    }

    pub fn words(&self, slots: std::ops::Range<usize>) -> Result<Vec<u64>> {
        slots.map(|i| self.u(i)).collect()
    }

    /// From and to which value of a trigger the record counts.
    pub fn range(&self, slot: usize) -> Result<[f32; 2]> {
        let (low, high) = (self.f(slot)?, self.f(slot + 1)?);
        if low > high {
            return Err("a range ends before it starts".into());
        }
        Ok([low, high])
    }

    pub fn sized(self, size: usize) -> Result<Self> {
        if self.0.len() != size {
            return Err(format!("a record has {} bytes instead of {size}", self.0.len()));
        }
        Ok(self)
    }
}

impl<'a> Blob<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        if data.len() > FILE_LIMIT {
            return Err("the file is too large".into());
        }
        if data.len() < 232 || !data.starts_with(b"QTI Chromatix Header\0") {
            return Err("this is not a Chromatix file".into());
        }
        if !data[40..].starts_with(b"Parameter Parser V1.4.0") {
            return Err("unknown version of the Chromatix format".into());
        }
        if u32_at(data, 28)? as usize != data.len() {
            return Err("the file is cut off or has extra bytes".into());
        }
        let mut parts = [&data[..0]; 3];
        for (i, part) in parts.iter_mut().enumerate() {
            let (kind, at, size) =
                (u64_at(data, 160 + 24 * i)?, u64_at(data, 168 + 24 * i)?, u64_at(data, 176 + 24 * i)?);
            if kind != i as u64 || at < 232 {
                return Err("unknown layout of the file".into());
            }
            *part = section(data, at, size)?;
        }
        let [symbols, pool, tree] = parts;
        if symbols.len() % 72 != 0 || symbols.len() / 72 > 100_000 || tree.len() % 24 != 0 || tree.len() / 24 > 100_000
        {
            return Err("a table of the file has the wrong size".into());
        }

        let mut blob = Blob {
            symbols: HashMap::new(),
            modules: HashMap::new(),
            nodes: Vec::new(),
            by_id: HashMap::new(),
            children: HashMap::new(),
            work: Cell::new(0),
        };
        for entry in symbols.chunks_exact(72) {
            let (name, mode) = (text(&entry[8..48])?, u32_at(entry, 48)? as i32);
            let data = section(pool, u64_at(entry, 56)?, u64_at(entry, 64)?)?;
            if mode < -1 || u32_at(entry, 52)? != 0 {
                return Err(format!("the entry {name} is damaged"));
            }
            let symbol = Symbol { name, module: mode >= 0, data };
            if blob.symbols.insert(u64_at(entry, 0)?, symbol).is_some()
                || mode >= 0 && blob.modules.insert((name, mode as u64), Record(data)).is_some()
            {
                return Err(format!("the entry {name} is there twice"));
            }
        }
        for (i, entry) in tree.chunks_exact(24).enumerate() {
            let node = Node {
                id: u64_at(entry, 0)?,
                kind: u32_at(entry, 8)?,
                value: u32_at(entry, 12)?,
                parent: u64_at(entry, 16)?,
            };
            if blob.by_id.insert(node.id, i).is_some() {
                return Err("a use case is there twice".into());
            }
            if node.id != node.parent {
                blob.children.entry(node.parent).or_default().push(i);
            }
            blob.nodes.push(node);
        }
        for node in &blob.nodes {
            blob.path(node.id)?;
        }
        Ok(blob)
    }

    /// From the root to this node.
    fn path(&self, mut id: u64) -> Result<Vec<&Node>> {
        let mut path = vec![];
        loop {
            let node = &self.nodes[*self.by_id.get(&id).ok_or("a use case is missing")?];
            path.push(node);
            if node.parent == id {
                break;
            }
            if path.len() > 64 {
                return Err("the use cases are nested too deeply".into());
            }
            id = node.parent;
        }
        if id != 0 {
            return Err("a use case has no parent".into());
        }
        path.reverse();
        Ok(path)
    }

    pub fn mode_path(&self, id: u64) -> Result<Value> {
        let node =
            |n: &&Node| map([("node", n.id.into()), ("type_code", n.kind.into()), ("value_code", n.value.into())]);
        Ok(Value::List(self.path(id)?.iter().map(node).collect()))
    }

    fn inner(&self, id: u64) -> impl Iterator<Item = &Node> {
        self.children.get(&id).into_iter().flatten().map(|i| &self.nodes[*i])
    }

    fn kind(&self, id: u64) -> Option<u32> {
        self.by_id.get(&id).map(|i| self.nodes[*i].kind)
    }

    /// The node itself, or one of the groups of modules in it: children with the same selector.
    fn holder(&self, id: u64, module: &str) -> Option<u64> {
        if self.modules.contains_key(&(module, id)) {
            return Some(id);
        }
        self.inner(id).filter(|n| Some(n.kind) == self.kind(id)).find_map(|n| self.holder(n.id, module))
    }

    /// Which node gives a module for this use case, as stock looks for it (ParameterSetManager::GetModule):
    /// the deepest one on the way down that has the module.
    pub fn node(&self, module: &str, wanted: Selectors) -> Result<u64> {
        let (mut id, mut best) = (0, self.holder(0, module));
        for (level, value) in (1..).zip(wanted) {
            let kind = level | (value << 16);
            let Some(next) = self.inner(id).find(|n| n.kind == kind && Some(kind) != self.kind(id)) else { break };
            id = next.id;
            best = self.holder(id, module).or(best);
        }
        best.ok_or_else(|| format!("the tuning has no {module}"))
    }

    /// The node in which the original keeps what only one of its two image processors needs.
    pub fn nested(&self, steps: &[(u32, u32)]) -> Result<u64> {
        steps.iter().try_fold(0, |id, (kind, value)| {
            let mut found = self.inner(id).filter(|n| (n.kind, n.value) == (*kind, *value));
            match (found.next(), found.next()) {
                (Some(node), None) => Ok(node.id),
                _ => Err("the tuning has no photos of several frames".into()),
            }
        })
    }

    /// The module of this node or of the closest node above it. There, children with the same value count too.
    pub fn nearest(&self, module: &str, id: u64) -> Result<u64> {
        let value = if module.ends_with("_bps") { 1 } else { 3 };
        for above in self.path(id)?.iter().rev() {
            let has = |id: u64| self.modules.contains_key(&(module, id)).then_some(id);
            let found = if above.id == id {
                has(id)
            } else {
                let fits = |n: &&Node| n.value == value && (above.id == 0 || n.kind == above.kind);
                self.inner(above.id).filter(fits).find_map(|n| has(n.id))
            };
            if let Some(found) = found {
                return Ok(found);
            }
        }
        Err(format!("the tuning has no {module}"))
    }

    pub fn module(&self, module: &str, node: u64) -> Result<Record<'a>> {
        self.modules.get(&(module, node)).copied().ok_or_else(|| format!("the tuning has no {module}"))
    }

    /// The records that a reference at this byte points to. `size` 0 takes records of any size.
    pub fn records(&self, from: Record, at: usize, name: &str, size: usize) -> Result<Vec<Record<'a>>> {
        let (count, id) = (u64_at(from.0, at)?, u64_at(from.0, at + 8)?);
        let symbol = self.symbols.get(&id).filter(|s| !s.module && s.name == name);
        let data = symbol.ok_or_else(|| format!("a reference to {name} leads elsewhere"))?.data;
        let count = usize::try_from(count).ok().filter(|n| (1..=1024).contains(n));
        let count = count.filter(|n| !data.is_empty() && data.len() % n == 0);
        let stride = count.map(|n| data.len() / n).filter(|n| size == 0 || *n == size);
        let stride = stride.ok_or_else(|| format!("{name} has the wrong size"))?;
        self.work.set(self.work.get() + data.len() / 8 + 1);
        if self.work.get() > WORK_LIMIT {
            return Err("the tuning is too large".into());
        }
        Ok(data.chunks_exact(stride).map(Record).collect())
    }

    /// The name of a version, as the files store it.
    pub fn revision(&self, root: Record, slot: usize) -> Result<Value> {
        let all = self.records(root, slot * 8, "revision", 0)?;
        Ok(text(&all.iter().map(|r| r.0).collect::<Vec<_>>().concat())?.into())
    }

    /// The records of one level for the module `stem`.
    pub fn level(&self, from: Record, slot: usize, stem: &str, level: &Level) -> Result<Vec<Record<'a>>> {
        // The manufacturer's own spelling.
        let stem = match level.name {
            "drc_gain" => stem.replace("linearization", "line-ization"),
            _ => stem.into(),
        };
        self.records(from, slot * 8, &format!("mod_{stem}_{}_data", level.name), level.size)
    }

    /// All ways from `root` down through `levels`, each with the record of every level.
    pub fn branches(
        &self,
        root: Record<'a>,
        slot: usize,
        stem: &str,
        levels: &[Level],
    ) -> Result<Vec<Vec<Record<'a>>>> {
        let Some((level, rest)) = levels.split_first() else { return Ok(vec![vec![]]) };
        let mut out = vec![];
        for record in self.level(root, slot, stem, level)? {
            for mut below in self.branches(record, level.next, stem, rest)? {
                below.insert(0, record);
                out.push(below);
            }
        }
        Ok(out)
    }
}

/// One level of the choice between tables: which records it has, and where the next level's reference is.
#[derive(Clone, Copy)]
pub struct Level {
    pub name: &'static str,
    pub size: usize,
    pub next: usize,
    /// Under which names an export has the triggers, and in which slot.
    pub keys: &'static [(&'static str, usize)],
}

pub const fn range(name: &'static str, keys: &'static [(&'static str, usize)]) -> Level {
    Level { name, size: 32, next: 2, keys }
}

pub const DRC: Level = range("drc_gain", &[("drc_gain", 0)]);
pub const HDR: Level = Level { name: "hdr_aec", size: 64, next: 6, keys: &[("hdr_triggers", 0)] };
pub const LED: Level = Level { name: "led_idx", size: 24, next: 1, keys: &[("led_index", 0)] };
pub const LENS: Level = range("lens_position", &[("lens_position", 0)]);

pub const fn aec(size: usize) -> Level {
    Level { name: "aec", size, next: 4, keys: &[("lux_index", 0), ("aec_gain", 2)] }
}

pub const fn cct(size: usize) -> Level {
    Level { name: "cct", size, next: 2, keys: &[("cct", 0)] }
}

/// The triggers of one branch.
pub fn selection(levels: &[Level], branch: &[Record]) -> Result<Value> {
    let mut out = vec![];
    for (level, record) in levels.iter().zip(branch) {
        for (key, slot) in level.keys {
            let value = match *key {
                "hdr_triggers" => ranges(record, &[0, 2, 4])?,
                "led_index" => record.u(*slot)?.into(),
                _ => record.range(*slot)?.into(),
            };
            out.push((key.to_string(), value));
        }
    }
    Ok(Value::Map(out))
}

pub fn ranges(record: &Record, slots: &[usize]) -> Result<Value> {
    Ok(Value::List(slots.iter().map(|s| record.range(*s).map(Value::from)).collect::<Result<_>>()?))
}

/// What a `.tree` file holds, see `parfocal_pipeline`'s reader.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Int(i64),
    Float(f64),
    Text(String),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    pub fn write(&self, out: &mut Vec<u8>) {
        fn text(out: &mut Vec<u8>, text: &str) {
            out.extend((text.len() as u32).to_le_bytes());
            out.extend(text.as_bytes());
        }
        match self {
            Self::Int(n) => {
                out.push(b'i');
                out.extend(n.to_le_bytes());
            }
            Self::Float(n) => {
                out.push(b'f');
                out.extend(n.to_le_bytes());
            }
            Self::Text(s) => {
                out.push(b's');
                text(out, s);
            }
            Self::List(items) => {
                out.push(b'l');
                out.extend((items.len() as u32).to_le_bytes());
                items.iter().for_each(|v| v.write(out));
            }
            Self::Map(members) => {
                out.push(b'd');
                out.extend((members.len() as u32).to_le_bytes());
                for (name, value) in members {
                    text(out, name);
                    value.write(out);
                }
            }
        }
    }

    pub fn push(&mut self, name: &str, value: impl Into<Value>) {
        if let Self::Map(members) = self {
            members.push((name.into(), value.into()));
        }
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Value> {
        match self {
            Self::Map(members) => members.iter_mut().find(|(n, _)| n == name).map(|(_, v)| v),
            _ => None,
        }
    }
}

pub fn map<'a>(members: impl IntoIterator<Item = (&'a str, Value)>) -> Value {
    Value::Map(members.into_iter().map(|(name, value)| (name.into(), value)).collect())
}

/// A list of what `each` makes of the items.
pub fn list<T>(items: impl IntoIterator<Item = T>, each: impl FnMut(T) -> Result<Value>) -> Result<Value> {
    Ok(Value::List(items.into_iter().map(each).collect::<Result<_>>()?))
}

impl From<u64> for Value {
    fn from(n: u64) -> Self {
        Self::Int(n as i64)
    }
}

impl From<u32> for Value {
    fn from(n: u32) -> Self {
        Self::Int(n.into())
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Self::Int(n)
    }
}

impl From<u8> for Value {
    fn from(n: u8) -> Self {
        Self::Int(n.into())
    }
}

impl From<f32> for Value {
    fn from(n: f32) -> Self {
        Self::Float(n.into())
    }
}

impl From<f64> for Value {
    fn from(n: f64) -> Self {
        Self::Float(n)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Text(s.into())
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(items: Vec<T>) -> Self {
        Self::List(items.into_iter().map(Into::into).collect())
    }
}

impl<T: Into<Value>, const N: usize> From<[T; N]> for Value {
    fn from(items: [T; N]) -> Self {
        Self::List(items.into_iter().map(Into::into).collect())
    }
}

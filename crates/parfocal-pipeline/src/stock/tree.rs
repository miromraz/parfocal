use super::{Refused, Result};

/// Tuning as a tree of lists and named members.
///
/// Each node starts with a type byte: `f` f64, `i` i64, `s` u32 length and text, `l` u32
/// count and nodes, `d` u32 count and pairs of text and node, `n` nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum Tree {
    Nothing,
    Number(f64),
    Text(String),
    List(Vec<Tree>),
    Members(Vec<(String, Tree)>),
}

impl Tree {
    pub fn parse(mut data: &[u8]) -> Result<Self> {
        let tree = Self::node(&mut data, 0)?;
        if !data.is_empty() {
            return Err(Refused("extra bytes after the tuning tree".into()));
        }
        Ok(tree)
    }

    fn node(data: &mut &[u8], depth: u32) -> Result<Self> {
        if depth > 32 {
            return Err(Refused("the tuning is nested too deeply".into()));
        }
        Ok(match take(data, 1)?[0] {
            b'n' => Self::Nothing,
            b'f' => Self::Number(f64::from_le_bytes(array(data)?)),
            b'i' => Self::Number(i64::from_le_bytes(array(data)?) as f64),
            b's' => Self::Text(text(data)?),
            // Not collected with a capacity: the count can be wrong.
            b'l' => Self::List((0..count(data)?).map(|_| Self::node(data, depth + 1)).collect::<Result<_>>()?),
            b'd' => Self::Members(
                (0..count(data)?).map(|_| Ok((text(data)?, Self::node(data, depth + 1)?))).collect::<Result<_>>()?,
            ),
            kind => return Err(Refused(format!("the tuning has an unknown node {kind}"))),
        })
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let count = |out: &mut Vec<u8>, n: usize| out.extend((n as u32).to_le_bytes());
        let text = |out: &mut Vec<u8>, s: &str| {
            count(out, s.len());
            out.extend(s.as_bytes());
        };
        match self {
            Self::Nothing => out.push(b'n'),
            Self::Number(n) => {
                out.push(b'f');
                out.extend(n.to_le_bytes());
            }
            Self::Text(s) => {
                out.push(b's');
                text(out, s);
            }
            Self::List(items) => {
                out.push(b'l');
                count(out, items.len());
                items.iter().for_each(|item| item.encode(out));
            }
            Self::Members(all) => {
                out.push(b'd');
                count(out, all.len());
                for (name, node) in all {
                    text(out, name);
                    node.encode(out);
                }
            }
        }
    }

    pub fn member(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Members(all) => all.iter().find(|(n, _)| n == name).map(|(_, node)| node),
            _ => None,
        }
    }

    pub fn get(&self, name: &str) -> Result<&Self> {
        self.member(name).ok_or_else(|| Refused(format!("the tuning lacks {name}")))
    }

    pub fn items(&self) -> &[Self] {
        match self {
            Self::List(items) => items,
            _ => &[],
        }
    }

    pub fn item(&self, index: usize) -> Result<&Self> {
        self.items().get(index).ok_or_else(|| Refused(format!("a list in the tuning lacks item {index}")))
    }

    pub fn number(&self) -> Result<f64> {
        match self {
            Self::Number(n) => Ok(*n),
            _ => Err(Refused("the tuning has something else instead of a number".into())),
        }
    }

    pub fn numbers(&self) -> Result<Vec<f64>> {
        self.items().iter().map(Self::number).collect()
    }
}

fn take<'a>(data: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
    let (taken, rest) = data.split_at_checked(count).ok_or_else(|| Refused("the tuning is cut off".into()))?;
    *data = rest;
    Ok(taken)
}

fn array<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    Ok(take(data, N)?.try_into().expect("take returns what was asked for"))
}

fn count(data: &mut &[u8]) -> Result<usize> {
    Ok(u32::from_le_bytes(array(data)?) as usize)
}

fn text(data: &mut &[u8]) -> Result<String> {
    let length = count(data)?;
    String::from_utf8(take(data, length)?.to_vec()).map_err(|_| Refused("the tuning has damaged text".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_kind_of_node() {
        let mut data = b"d\x02\0\0\0\x01\0\0\0al\x03\0\0\0f".to_vec();
        data.extend(1.5f64.to_le_bytes());
        data.push(b'i');
        data.extend((-2i64).to_le_bytes());
        data.extend(b"n\x01\0\0\0bs\x02\0\0\0hi");
        let tree = Tree::parse(&data).unwrap();
        let list = tree.get("a").unwrap();
        assert_eq!((list.item(0).unwrap().number(), list.item(1).unwrap().number()), (Ok(1.5), Ok(-2.0)));
        assert_eq!((list.item(2).unwrap(), tree.get("b").unwrap()), (&Tree::Nothing, &Tree::Text("hi".into())));
        let mut again = vec![];
        tree.encode(&mut again);
        assert_eq!(Tree::parse(&again).unwrap(), tree);
        assert!(list.numbers().is_err() && list.item(3).is_err() && tree.get("c").is_err());
        for end in 0..data.len() {
            assert!(Tree::parse(&data[..end]).is_err(), "{end}");
        }
        assert!(Tree::parse(&b"l\x01\0\0\0".repeat(40)).is_err());
        assert!(Tree::parse(b"l\xff\xff\xff\xff").is_err());
    }
}

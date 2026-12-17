//! Capability labels shared by all target kinds. A configured label describes
//! the environment. It can't grant permissions or change a connector contract.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selector {
    pub name: String,
    comparison: Comparison,
    value: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Comparison {
    Present,
    Matches,
    Exact,
    Higher,
    Lower,
    AtLeast,
    AtMost,
}

fn numeric(v: &str) -> Option<Vec<u32>> {
    let mut pieces = Vec::new();
    for part in v.split('.') {
        if pieces.len() >= 16 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        pieces.push(part.parse().ok()?);
    }
    while pieces.last() == Some(&0) {
        pieces.pop();
    }
    Some(pieces)
}

impl Selector {
    pub fn parse(text: &str) -> Option<Self> {
        let Some(start) = text.find(['=', '<', '>']) else {
            return (!text.is_empty()).then(|| Self {
                name: text.into(),
                comparison: Comparison::Present,
                value: String::new(),
            });
        };
        let (name, test) = text.split_at(start);
        let name = name.strip_suffix(':').unwrap_or(name);
        if !crate::config::valid_name(name) {
            return None;
        }
        let (comparison, value) = [
            (">=", Comparison::AtLeast),
            ("<=", Comparison::AtMost),
            ("==", Comparison::Exact),
            ("=", Comparison::Matches),
            (">", Comparison::Higher),
            ("<", Comparison::Lower),
        ]
        .into_iter()
        .find_map(|(prefix, op)| test.strip_prefix(prefix).map(|v| (op, v)))?;
        if value.is_empty() || value.contains(['<', '>', '=']) {
            return None;
        }
        if !matches!(comparison, Comparison::Matches | Comparison::Exact) {
            numeric(value)?;
        }
        Some(Self { name: name.into(), comparison, value: value.into() })
    }

    fn accepts(&self, tag: &str) -> bool {
        let Some((key, value)) = tag.split_once('=') else {
            return self.comparison == Comparison::Present && tag == self.name;
        };
        if key != self.name {
            return false;
        }
        match self.comparison {
            Comparison::Present => true,
            Comparison::Exact => value == self.value,
            Comparison::Matches => {
                value == self.value
                    || (numeric(value).is_some()
                        && numeric(&self.value).is_some()
                        && value.strip_prefix(&self.value).is_some_and(|s| s.starts_with('.')))
            }
            op => {
                let Some((v, limit)) = numeric(value).zip(numeric(&self.value)) else {
                    return false;
                };
                match op {
                    Comparison::AtLeast => v >= limit,
                    Comparison::AtMost => v <= limit,
                    Comparison::Higher => v > limit,
                    Comparison::Lower => v < limit,
                    _ => unreachable!(),
                }
            }
        }
    }

    /// All bounds on one key must hold for a single advertised value.
    pub fn satisfied(&self, selectors: &[Selector], tags: &[String]) -> bool {
        tags.iter().any(|tag| {
            self.accepts(tag) && selectors.iter().filter(|s| s.name == self.name && *s != self).all(|s| s.accepts(tag))
        })
    }
}

impl std::fmt::Display for Selector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let op = match self.comparison {
            Comparison::Present => "",
            Comparison::Matches => "=",
            Comparison::Exact => "==",
            Comparison::Higher => ">",
            Comparison::Lower => "<",
            Comparison::AtLeast => ">=",
            Comparison::AtMost => "<=",
        };
        write!(f, "{}{op}{}", self.name, self.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numeric_comparisons_handle_components_and_multiple_offers() {
        let tags = vec!["sdk=16.10".into(), "sdk=19.2".into(), "team=studio".into(), "quiet".into()];
        for s in ["sdk", "sdk>=16.2", "sdk>=19.2.0", "sdk=16", "sdk<17", "team=studio", "quiet"] {
            assert!(Selector::parse(s).unwrap().accepts_for_test(&tags), "{s}");
        }
        for s in ["sdk=16.1", "sdk==16", "sdk>=20", "team=stu", "sdk<16.2"] {
            assert!(!Selector::parse(s).unwrap().accepts_for_test(&tags), "{s}");
        }
        let range = [Selector::parse("sdk>17").unwrap(), Selector::parse("sdk<19").unwrap()];
        assert!(!range[0].satisfied(&range, &tags));
        assert!(Selector::parse("sdk>=latest").is_none());
    }
    impl Selector {
        fn accepts_for_test(&self, tags: &[String]) -> bool {
            self.satisfied(std::slice::from_ref(self), tags)
        }
    }
}

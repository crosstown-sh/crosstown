//! Count actual cases, never both cases and a containing suite's totals.
//! XML stays at the execution site. Only bounded diagnostics leave it.
use anyhow::{Context, Result, bail, ensure};
use quick_xml::{Reader, XmlVersion, events::Event};
use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub tests: u64,
    pub failures: u64,
    pub errors: u64,
    pub skipped: u64,
    pub failed: Vec<Failure>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub suite: String,
    pub name: String,
    pub kind: String,
    pub message: String,
}

#[derive(Default)]
struct Case {
    name: String,
    kind: Option<String>,
    message: String,
    text: bool,
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(1024)
        .collect()
}

impl Summary {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.tests <= 10_000_000
                && self.skipped <= self.tests
                && self.failures <= self.tests
                && self.errors <= self.tests
                && self.failures + self.errors + self.skipped <= self.tests
                && self.failed.iter().filter(|f| f.kind == "failure").count() as u64 == self.failures
                && self.failed.iter().filter(|f| f.kind == "error").count() as u64 == self.errors
                && self.failed.len() as u64 == self.failures + self.errors
                && self.failed.iter().all(|f| [&f.suite, &f.name, &f.message]
                    .iter()
                    .all(|s| s.len() <= 4096 && !s.contains(char::is_control))),
            "invalid JUnit counts or diagnostics"
        );
        Ok(())
    }

    pub fn parse(&mut self, xml: &[u8]) -> Result<()> {
        let mut parser = Reader::from_reader(xml);
        parser.config_mut().expand_empty_elements = true;
        parser.config_mut().check_comments = true;
        let mut depth = 0usize;
        let mut root = false;
        let mut suites = Vec::<String>::new();
        let mut case = None::<Case>;
        let mut bytes = 0;
        loop {
            let mut content = None;
            match parser.read_event()? {
                Event::Start(tag) => {
                    let local = tag.local_name();
                    let name = local.as_ref();
                    if depth == 0 {
                        ensure!(!root && matches!(name, b"testsuites" | b"testsuite"), "expected one JUnit root");
                        root = true;
                    }
                    depth += 1;
                    ensure!(depth <= 128, "JUnit nesting too deep");
                    let (mut label, mut message) = (String::new(), String::new());
                    for a in tag.attributes() {
                        let attr = a?;
                        let value = attr.decoded_and_normalized_value(XmlVersion::default(), parser.decoder())?;
                        match attr.key.as_ref() {
                            b"name" => label = first_line(&value),
                            b"message" => message = first_line(&value),
                            _ => (),
                        }
                    }
                    match name {
                        b"testsuite" => {
                            ensure!(case.is_none(), "suite inside a test case");
                            suites.push(label);
                        }
                        b"testcase" => {
                            ensure!(case.is_none() && !suites.is_empty(), "invalid test case");
                            case = Some(Case { name: label, ..Case::default() });
                        }
                        b"failure" | b"error" | b"skipped" => {
                            if let Some(c) = case.as_mut()
                                && c.kind.is_none()
                            {
                                c.kind = Some(std::str::from_utf8(name)?.into());
                                c.text = message.is_empty();
                                c.message = message;
                            }
                        }
                        _ => (),
                    }
                }
                Event::End(tag) => {
                    depth = depth.checked_sub(1).context("unexpected closing tag")?;
                    match tag.local_name().as_ref() {
                        b"testsuite" => {
                            suites.pop().context("unexpected end of suite")?;
                        }
                        b"testcase" => {
                            let c = case.take().context("unexpected end of case")?;
                            self.tests += 1;
                            match c.kind.as_deref() {
                                Some("skipped") => self.skipped += 1,
                                Some(kind) => {
                                    if kind == "error" {
                                        self.errors += 1;
                                    } else {
                                        self.failures += 1;
                                    }
                                    let suite = suites.last().cloned().unwrap_or_default();
                                    let message = first_line(&c.message);
                                    bytes += message.len() + c.name.len() + suite.len();
                                    ensure!(
                                        bytes <= super::MAX_REPORT as usize && self.failed.len() < 10000,
                                        "too many failure details"
                                    );
                                    self.failed.push(Failure { kind: kind.into(), suite, name: c.name, message });
                                }
                                None => (),
                            }
                        }
                        b"failure" | b"error" | b"skipped" => {
                            if let Some(c) = case.as_mut() {
                                c.text = false;
                            }
                        }
                        _ => (),
                    }
                }
                Event::Text(t) => content = Some(t.decode()?.into_owned()),
                Event::CData(t) => content = Some(t.decode()?.into_owned()),
                Event::GeneralRef(r) => {
                    let value = if let Some(ch) = r.resolve_char_ref()? {
                        ch.to_string()
                    } else {
                        quick_xml::escape::resolve_predefined_entity(&r.decode()?)
                            .context("unknown XML entity")?
                            .to_owned()
                    };
                    content = Some(value);
                }
                Event::DocType(_) => bail!("JUnit DTDs are disabled"),
                Event::Eof => break,
                _ => (),
            }
            if let Some(text) = content {
                ensure!(depth > 0 || text.trim().is_empty(), "unexpected text outside JUnit document");
                if let Some(c) = case.as_mut()
                    && c.text
                    && c.message.len() < 8192
                {
                    c.message.extend(text.chars().take(8192));
                }
            }
        }
        ensure!(root && depth == 0 && suites.is_empty() && case.is_none(), "incomplete JUnit document");
        self.validate()
    }
}

#[test]
fn parser_trial_junit() {
    let seed = br#"<testsuite name="suite"><testcase name="case"><error>one &amp; two</error></testcase></testsuite>"#;
    crate::parser_trials::exercise(seed, |xml| {
        let mut summary = Summary::default();
        if summary.parse(xml).is_err() {
            return false;
        }
        summary.validate().unwrap();
        assert!(summary.failed.len() <= 10_000);
        assert!(summary.failed.iter().all(|f| f.message.chars().count() <= 1024));
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aggregates_cases_once_and_keeps_first_messages() {
        let mut s = Summary::default();
        s.parse(
            br#"<testsuites tests="999"><testsuite name="outer"><testsuite name="a &amp; b">
            <testcase name="ok"/><testcase name="failure"><failure> x &lt; y
            details</failure><failure message="ignored"/></testcase></testsuite>
            <testcase name="err"><error message="bad &quot;value&quot;">other</error></testcase>
            <testcase name="off"><skipped/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        s.parse(b"<testsuite><testcase name='next'/></testsuite>").unwrap();
        assert_eq!((s.tests, s.failures, s.errors, s.skipped), (5, 1, 1, 1));
        assert_eq!(s.failed[0].suite, "a & b");
        assert_eq!(s.failed[0].message, "x < y");
        assert_eq!(s.failed[1].message, "bad \"value\"");
    }
    #[test]
    fn refuses_incomplete_or_ambiguous_documents() {
        for bad in [
            "",
            "<testsuite>",
            "<testsuite/><testsuite/>",
            "<testcase/>",
            "<testsuite>&unknown;</testsuite>",
            "<!DOCTYPE testsuite><testsuite/>",
        ] {
            assert!(Summary::default().parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}

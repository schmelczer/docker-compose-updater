use super::parser::{parse_document, ComposeFile};
use anyhow::{ensure, Context, Result};
use saphyr_parser::{Event, Parser, ScalarStyle};
use serde_yaml::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

impl ComposeFile {
    pub(super) fn replace_image_tags<'a>(
        &self,
        tags: &'a BTreeMap<String, String>,
    ) -> Result<(String, HashSet<&'a str>)> {
        let mut images = HashSet::new();
        for service in tags.keys() {
            images.insert(
                self.document["services"][service]["image"]
                    .as_str()
                    .context("Service has no image property")?,
            );
        }

        let original = &self.original_content;
        let offsets: Vec<_> = original
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(original.len()))
            .collect();
        let mut candidates = Vec::new();
        for event in Parser::new_from_str(original) {
            let (Event::Scalar(image, style, _, _), span) =
                event.context("Could not locate Compose YAML scalars")?
            else {
                continue;
            };
            if !images.contains(image.as_ref()) {
                continue;
            };
            let (_, tag) = image.rsplit_once(':').expect("matched versioned image");
            let (&start, &end) = offsets
                .get(span.start.index())
                .zip(offsets.get(span.end.index()))
                .context("Invalid Compose YAML scalar span")?;
            let raw = original
                .get(start..end)
                .context("Invalid Compose YAML scalar span")?;
            if let Some(range) = tag_range(raw, style, tag) {
                candidates.push((start + range.start..start + range.end, image.into_owned()));
            }
        }

        // Give each source scalar a distinct tag, then let YAML itself resolve
        // inheritance. This maps all service images to their source in one parse.
        let mut prefix = String::from("dcu-source-");
        let serialized = serde_yaml::to_string(&self.document)?;
        while serialized.contains(&prefix) {
            prefix.push('x');
        }
        let mut probes = HashMap::new();
        let mut marked_text = String::with_capacity(original.len());
        let mut offset = 0;
        for (index, (range, image)) in candidates.iter().enumerate() {
            let repository = image.rsplit_once(':').context("Image has no tag")?.0;
            let marker = format!("{prefix}{index}");
            probes.insert(format!("{repository}:{marker}"), index);
            marked_text.push_str(&original[offset..range.start]);
            marked_text.push_str(&marker);
            offset = range.end;
        }
        marked_text.push_str(&original[offset..]);
        let mut marked = compose_settings(parse_document(&marked_text)?);
        let mut requested = BTreeMap::<usize, &str>::new();
        let mut blocked = HashSet::new();
        let mut sources = Vec::new();
        for (service, tag) in tags {
            let value = &mut marked["services"][service]["image"];
            if let Some(&index) = value.as_str().and_then(|s| probes.get(s)) {
                if requested
                    .insert(index, tag)
                    .is_some_and(|previous| previous != tag)
                {
                    blocked.insert(index);
                }
                sources.push((service.as_str(), index));
                *value = Value::Null;
            }
        }
        // A marker still present in any setting (including a key or another
        // service's image) makes updating that source unsafe.
        block_referenced_sources(&marked, &probes, &mut blocked);
        let mut content = String::with_capacity(original.len());
        let mut offset = 0;
        for (index, (range, _)) in candidates.iter().enumerate() {
            if let Some(tag) = requested.get(&index).filter(|_| !blocked.contains(&index)) {
                content.push_str(&original[offset..range.start]);
                content.push_str(tag);
                offset = range.end;
            }
        }
        content.push_str(&original[offset..]);
        let mut expected = compose_settings(self.document.clone());
        let mut applied = HashSet::new();
        for (service, index) in sources {
            if !blocked.contains(&index) {
                let repository = candidates[index].1.rsplit_once(':').unwrap().0;
                expected["services"][service]["image"] =
                    format!("{repository}:{}", tags[service]).into();
                applied.insert(service);
            }
        }
        ensure!(
            compose_settings(parse_document(&content)?) == expected,
            "Could not verify Compose image edits"
        );
        Ok((content, applied))
    }
}

fn block_referenced_sources(
    value: &Value,
    probes: &HashMap<String, usize>,
    blocked: &mut HashSet<usize>,
) {
    match value {
        Value::Mapping(mapping) => {
            for (key, value) in mapping {
                block_referenced_sources(key, probes, blocked);
                block_referenced_sources(value, probes, blocked);
            }
        }
        Value::Sequence(values) => {
            for value in values {
                block_referenced_sources(value, probes, blocked);
            }
        }
        Value::Tagged(tagged) => block_referenced_sources(&tagged.value, probes, blocked),
        Value::String(s) => {
            if let Some(&index) = probes.get(s) {
                blocked.insert(index);
            }
        }
        _ => {}
    }
}

fn compose_settings(mut value: Value) -> Value {
    fn remove_extensions(value: &mut Value) {
        if let Some(mapping) = value.as_mapping_mut() {
            mapping.retain(|key, _| !key.as_str().is_some_and(|key| key.starts_with("x-")));
        }
    }

    // Compose ignores extension fields, which can contain the image anchors.
    remove_extensions(&mut value);
    if let Some(services) = value.get_mut("services").and_then(Value::as_mapping_mut) {
        for service in services.values_mut() {
            remove_extensions(service);
        }
    }
    value
}

fn tag_range(raw: &str, style: ScalarStyle, tag: &str) -> Option<Range<usize>> {
    if style != ScalarStyle::DoubleQuoted || !raw.contains('\\') {
        let start = raw.rfind(tag)?;
        return Some(start..start + tag.len());
    }

    // A double-quoted tag may spell a character with a YAML hex escape.
    // Map decoded characters back to their original byte ranges.
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut chars = inner.char_indices().peekable();
    let mut ranges = Vec::new();
    while let Some((start, mut character)) = chars.next() {
        if character == '\\' {
            let (_, escape) = chars.next()?;
            let hex_digits = match escape {
                'x' => 2,
                'u' => 4,
                'U' => 8,
                '\r' | '\n' => {
                    if escape == '\r' {
                        chars.next_if(|(_, next)| *next == '\n');
                    }
                    while chars
                        .next_if(|(_, next)| matches!(next, ' ' | '\t'))
                        .is_some()
                    {}
                    continue;
                }
                _ => 0,
            };
            // The remaining YAML escapes decode to characters that cannot be in an OCI tag.
            character = if hex_digits == 0 {
                '\0'
            } else {
                let mut codepoint = 0;
                for _ in 0..hex_digits {
                    codepoint = codepoint * 16 + chars.next()?.1.to_digit(16)?;
                }
                char::from_u32(codepoint)?
            };
        }
        let end = chars.peek().map_or(inner.len(), |(offset, _)| *offset);
        ranges.push((character, start + 1..end + 1));
    }

    let suffix = ranges.get(ranges.len().checked_sub(tag.len())?..)?;
    if suffix
        .iter()
        .map(|(character, _)| *character)
        .eq(tag.chars())
    {
        Some(suffix.first()?.1.start..suffix.last()?.1.end)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_reference_spelling_comments_and_line_endings() {
        let yaml = concat!(
            "\u{feff}# Comments: café 🐳\r\n",
            "services:\r\n",
            "  web: { 'image': 'index.docker.io/library/nginx:1.0.0', command: nginx:1.0.0 } # 1.0.0\r\n",
            "  db:\r\n",
            "    image: registry.example:5000/db:1.0.0 # keep 1.0.0\r\n",
            "    environment: { UNRELATED: 'registry.example:5000/db:1.0.0' }",
        );
        let tags = BTreeMap::from([
            ("web".to_owned(), "2.0.0".to_owned()),
            ("db".to_owned(), "10.2.0".to_owned()),
        ]);
        let (updated, applied) = ComposeFile::parse(yaml)
            .unwrap()
            .replace_image_tags(&tags)
            .unwrap();
        assert_eq!(applied, HashSet::from(["web", "db"]));
        assert_eq!(
            updated,
            yaml.replace("nginx:1.0.0'", "nginx:2.0.0'")
                .replace("db:1.0.0 #", "db:10.2.0 #")
        );
    }

    #[test]
    fn updates_shared_images_at_their_source() {
        let yaml = r#"
x-image: &image "nginx:\x31.0.0"
x-base: &base {image: *image}
x-derived: &derived {<<: *base}
services:
  web: *derived
  worker:
    <<: [*derived, {image: nginx:0.9.0}]
  override: {<<: *derived, image: nginx:0.9.0}
  literal:
    image: >- # allow only this tag to change
      example:4.0.0
"#;
        let mut tags = BTreeMap::from([
            ("web".to_owned(), "2.0.0".to_owned()),
            ("worker".to_owned(), "2.0.0".to_owned()),
            ("literal".to_owned(), "5.0.0".to_owned()),
        ]);
        let file = ComposeFile::parse(yaml).unwrap();
        let (updated, applied) = file.replace_image_tags(&tags).unwrap();
        assert_eq!(applied, HashSet::from(["web", "worker", "literal"]));
        assert_eq!(
            updated,
            yaml.replace(r"\x31.0.0", "2.0.0")
                .replace("example:4.0.0", "example:5.0.0")
        );

        tags.remove("worker");
        let (updated, applied) = file.replace_image_tags(&tags).unwrap();
        assert_eq!(applied, HashSet::from(["literal"]));
        assert_eq!(updated, yaml.replace("example:4.0.0", "example:5.0.0"));
    }

    #[test]
    fn protects_non_image_aliases_and_applies_independent_edits() {
        let yaml = r#"
x-image: &image nginx:1.0.0
services:
  web:
    image: *image
    labels: {old_image: *image}
  worker: {image: 'nginx:1.0.0'}
"#;
        let tags = BTreeMap::from([
            ("web".to_owned(), "2.0.0".to_owned()),
            ("worker".to_owned(), "2.0.0".to_owned()),
        ]);
        let (updated, applied) = ComposeFile::parse(yaml)
            .unwrap()
            .replace_image_tags(&tags)
            .unwrap();
        assert_eq!(applied, HashSet::from(["worker"]));
        assert_eq!(updated, yaml.replace("nginx:1.0.0'", "nginx:2.0.0'"));
    }
}

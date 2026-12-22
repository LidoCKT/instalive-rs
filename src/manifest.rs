use crate::util::{
    parse_datetime, parse_frame_rate, parse_iso8601_duration, render_template, resolve_url,
};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, FixedOffset};
use roxmltree::{Document, Node};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub timestamp: i64,
    pub duration: i64,
}

#[derive(Debug, Clone)]
pub struct Representation {
    pub id: String,
    pub kind: String,
    pub mime_type: String,
    pub codecs: String,
    pub bandwidth: u64,
    pub width: u32,
    pub height: u32,
    pub frame_rate: f64,
    pub label: String,
    pub timescale: i64,
    pub initialization: String,
    pub media: String,
    pub segments: Vec<Segment>,
    pub number_media: Option<String>,
    pub number_end: Option<i64>,
}

impl Representation {
    pub fn resolution(&self) -> String {
        if self.kind == "video" {
            format!("{}x{}", self.width, self.height)
        } else {
            "audio".to_string()
        }
    }
}

#[derive(Debug, Clone)]
pub struct Manifest {
    pub manifest_type: String,
    pub minimum_update_period: f64,
    pub availability_start: Option<DateTime<FixedOffset>>,
    pub availability_end: Option<DateTime<FixedOffset>>,
    pub media_duration: Option<f64>,
    pub representations: Vec<Representation>,
}

fn children_by_name<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Vec<Node<'a, 'input>> {
    node.children()
        .filter(|child| child.is_element() && child.tag_name().name() == name)
        .collect()
}

fn first_child_by_name<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
}

fn segment_template<'a, 'input>(
    adaptation: Node<'a, 'input>,
    representation: Node<'a, 'input>,
) -> Option<(HashMap<String, String>, Node<'a, 'input>)> {
    let adaptation_template = first_child_by_name(adaptation, "SegmentTemplate");
    let representation_template = first_child_by_name(representation, "SegmentTemplate");
    if adaptation_template.is_none() && representation_template.is_none() {
        return None;
    }
    let mut attributes = HashMap::new();
    if let Some(tpl) = adaptation_template {
        for attr in tpl.attributes() {
            attributes.insert(attr.name().to_string(), attr.value().to_string());
        }
    }
    if let Some(tpl) = representation_template {
        for attr in tpl.attributes() {
            attributes.insert(attr.name().to_string(), attr.value().to_string());
        }
    }
    let timeline = representation_template
        .and_then(|tpl| first_child_by_name(tpl, "SegmentTimeline"))
        .or_else(|| {
            adaptation_template.and_then(|tpl| first_child_by_name(tpl, "SegmentTimeline"))
        })?;
    Some((attributes, timeline))
}

pub fn expand_timeline(timeline: Node<'_, '_>, end_timestamp: Option<i64>) -> Result<Vec<Segment>> {
    let entries = children_by_name(timeline, "S");
    let mut output = Vec::new();
    let mut current: Option<i64> = None;

    for (index, entry) in entries.iter().enumerate() {
        let duration: i64 = entry
            .attribute("d")
            .ok_or_else(|| anyhow!("SegmentTimeline S element missing @d"))?
            .parse()?;
        if let Some(t_val) = entry.attribute("t") {
            current = Some(t_val.parse()?);
        }
        let mut cur =
            current.ok_or_else(|| anyhow!("SegmentTimeline starts without an S@t value"))?;
        let mut repeat: i64 = entry.attribute("r").unwrap_or("0").parse()?;
        if repeat == -1 {
            let mut boundary = end_timestamp;
            if index + 1 < entries.len() {
                if let Some(next_t) = entries[index + 1].attribute("t") {
                    boundary = Some(next_t.parse()?);
                }
            }
            repeat = match boundary {
                Some(b) if duration > 0 => ((b - cur - 1).div_euclid(duration)).max(0),
                _ => 0,
            };
        }
        for _ in 0..=repeat {
            output.push(Segment {
                timestamp: cur,
                duration,
            });
            cur += duration;
        }
        current = Some(cur);
    }
    Ok(output)
}

pub fn parse_manifest(xml_text: &str, base_url: &str) -> Result<Manifest> {
    let doc = Document::parse(xml_text)
        .map_err(|e| anyhow!("Response is not a valid DASH MPD: {e}"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "MPD" {
        bail!(
            "Expected MPD root element, got {:?}",
            root.tag_name().name()
        );
    }

    let media_duration = parse_iso8601_duration(root.attribute("mediaPresentationDuration"))?;
    let period = root
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == "Period")
        .ok_or_else(|| anyhow!("MPD contains no Period"))?;

    let mut representations = Vec::new();
    for adaptation in children_by_name(period, "AdaptationSet") {
        let adaptation_mime = adaptation.attribute("mimeType").unwrap_or("");
        let adaptation_kind = adaptation.attribute("contentType").unwrap_or("");
        let adaptation_codecs = adaptation.attribute("codecs").unwrap_or("");

        for node in children_by_name(adaptation, "Representation") {
            let Some((template, timeline)) = segment_template(adaptation, node) else {
                continue;
            };
            let representation_id = node.attribute("id").unwrap_or("").to_string();
            let mime_type = node.attribute("mimeType").unwrap_or(adaptation_mime).to_string();
            let codecs = node.attribute("codecs").unwrap_or(adaptation_codecs).to_string();
            let mut kind = if !adaptation_kind.is_empty() {
                adaptation_kind.to_string()
            } else {
                mime_type.split('/').next().unwrap_or("").to_string()
            };
            if kind != "video" && kind != "audio" {
                kind = if codecs.starts_with("avc")
                    || codecs.starts_with("hev")
                    || codecs.starts_with("hvc")
                    || codecs.starts_with("vp")
                {
                    "video".to_string()
                } else {
                    "audio".to_string()
                };
            }
            let timescale: i64 = template
                .get("timescale")
                .map(String::as_str)
                .unwrap_or("1")
                .parse()?;
            let duration_units = media_duration.map(|d| (d * timescale as f64) as i64);
            let segments = expand_timeline(timeline, duration_units)?;
            let Some(initialization) = template.get("initialization").filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(media) = template.get("media").filter(|s| !s.is_empty()) else {
                continue;
            };
            let predicted_media = timeline.attribute("FBPredictedMedia");
            let number_end = timeline
                .attribute("FBPredictedMediaEndNumber")
                .filter(|s| !s.is_empty())
                .map(|s| s.parse::<i64>())
                .transpose()?;
            let label = node
                .attribute("FBQualityLabel")
                .or_else(|| node.attribute("qualityLabel"))
                .unwrap_or("")
                .to_string();

            let init_url = resolve_url(
                base_url,
                &render_template(initialization, &representation_id, None, None),
            )?;
            let media_url = resolve_url(
                base_url,
                &render_template(media, &representation_id, None, None),
            )?;
            let number_media = match predicted_media {
                Some(pm) => Some(resolve_url(
                    base_url,
                    &render_template(pm, &representation_id, None, None),
                )?),
                None => None,
            };

            representations.push(Representation {
                id: representation_id,
                kind,
                mime_type,
                codecs,
                bandwidth: node.attribute("bandwidth").unwrap_or("0").parse().unwrap_or(0),
                width: node.attribute("width").unwrap_or("0").parse().unwrap_or(0),
                height: node.attribute("height").unwrap_or("0").parse().unwrap_or(0),
                frame_rate: parse_frame_rate(node.attribute("frameRate")),
                label,
                timescale,
                initialization: init_url,
                media: media_url,
                segments,
                number_media,
                number_end,
            });
        }
    }

    if representations.is_empty() {
        bail!("MPD contains no supported SegmentTemplate representations");
    }

    Ok(Manifest {
        manifest_type: root.attribute("type").unwrap_or("static").to_string(),
        minimum_update_period: parse_iso8601_duration(root.attribute("minimumUpdatePeriod"))?
            .unwrap_or(0.0),
        availability_start: parse_datetime(root.attribute("availabilityStartTime"))?,
        availability_end: parse_datetime(root.attribute("availabilityEndTime"))?,
        media_duration,
        representations,
    })
}

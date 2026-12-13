//! Validates the single-VM, single-disk OVF profile understood by project imports.

mod hardware;

use std::collections::HashSet;

use roxmltree::{Document, Node, ParsingOptions};

// DSP8023 1.1 envelope used by the Proxmox OVF importer.
const OVF: &str = "http://schemas.dmtf.org/ovf/envelope/1";
const XSI: &str = "http://www.w3.org/2001/XMLSchema-instance";
const XML: &str = "http://www.w3.org/XML/1998/namespace";

type Element<'a> = Node<'a, 'a>;

#[derive(Clone, Copy)]
pub(super) enum DiskFormat {
    Raw,
    Qcow2,
    StreamOptimized,
}

impl DiskFormat {
    fn parse(uri: &str, name: &str) -> Option<Self> {
        let uri = reqwest::Url::parse(uri).ok()?;
        let label = uri
            .fragment()
            .or_else(|| uri.path_segments()?.next_back())?;
        let (format, suffix) = match label {
            "raw" => (Self::Raw, ".raw"),
            "qcow2" => (Self::Qcow2, ".qcow2"),
            "streamOptimized" => (Self::StreamOptimized, ".vmdk"),
            _ => return None,
        };
        name.ends_with(suffix).then_some(format)
    }
}

pub(super) struct Disk {
    pub(super) format: DiskFormat,
    pub(super) capacity: u64,
    pub(super) name: String,
    pub(super) size: Option<u64>,
}

pub(super) fn identifier(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-~".contains(&byte))
}

pub(super) fn disk(bytes: &[u8]) -> Option<Disk> {
    let text = std::str::from_utf8(bytes).ok()?;
    let doc = Document::parse_with_options(
        text,
        ParsingOptions {
            nodes_limit: 16_384,
            ..Default::default()
        },
    )
    .ok()?;
    if doc.descendants().any(|node| node.is_pi()) || !utf8_xml_declaration(text) {
        return None;
    }
    let root = doc.root_element();
    if !root.has_tag_name((OVF, "Envelope"))
        || !root
            .descendants()
            .filter(Node::is_element)
            .all(supported_xml_attributes)
    {
        return None;
    }
    let mut envelope = elements(root)?;
    let refs = take(&mut envelope, "References")?;
    let mut references = elements(refs)?;
    let file = take(&mut references, "File")?;
    let file_id = attr(file, "id").filter(|id| identifier(id))?;
    let file_name = attr(file, "href").filter(|name| identifier(name) && !name.contains('~'))?;
    let size = optional_u64(attr(file, "size"))?;
    if references.next().is_some()
        || !empty(file)
        || attr(file, "chunkSize").is_some()
        || attr(file, "compression").is_some_and(|c| !c.is_empty())
    {
        return None;
    }
    let (mut disk, mut networks) = (None, None);
    for section in envelope.by_ref() {
        match section.tag_name().name() {
            "DiskSection" if section.has_tag_name((OVF, "DiskSection")) && disk.is_none() => {
                disk = Some(read_disk(section, file_id, file_name)?);
            }
            "NetworkSection"
                if section.has_tag_name((OVF, "NetworkSection")) && networks.is_none() =>
            {
                networks = Some(read_networks(section)?);
            }
            "VirtualSystem" if section.has_tag_name((OVF, "VirtualSystem")) => {
                if envelope.next().is_some() {
                    return None;
                }
                let (disk_id, capacity, format) = disk?;
                read_vm(section, disk_id, &networks.unwrap_or_default())?;
                return Some(Disk {
                    name: file_name.to_owned(),
                    size,
                    capacity,
                    format,
                });
            }
            _ => return None,
        }
    }
    None
}

// roxmltree consumes the declaration without exposing its values. Keep both
// XML readers on XML 1.0 and UTF-8.
fn utf8_xml_declaration(xml: &str) -> bool {
    let Some(declaration) = xml
        .strip_prefix('\u{feff}')
        .unwrap_or(xml)
        .strip_prefix("<?xml")
    else {
        return true;
    };
    let Some((mut attributes, _)) = declaration.split_once("?>") else {
        return false;
    };
    for (name, accepted) in [
        ("version", &["1.0"][..]),
        ("encoding", &["UTF-8"][..]),
        ("standalone", &["yes", "no"][..]),
    ] {
        let Some(rest) = attributes.trim_ascii_start().strip_prefix(name) else {
            if name == "version" {
                return false;
            }
            continue;
        };
        let Some(value) = rest
            .trim_ascii_start()
            .strip_prefix('=')
            .map(str::trim_ascii_start)
        else {
            return false;
        };
        let Some(quote @ ('\'' | '"')) = value.chars().next() else {
            return false;
        };
        let Some((value, rest)) = value[1..].split_once(quote) else {
            return false;
        };
        if !accepted
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(value))
        {
            return false;
        }
        attributes = rest;
    }
    attributes.trim_ascii().is_empty()
}

fn read_disk<'a>(
    section: Element<'a>,
    file_id: &str,
    file_name: &str,
) -> Option<(&'a str, u64, DiskFormat)> {
    let mut children = section_body(section)?;
    let disk = take(&mut children, "Disk")?;
    let id = attr(disk, "diskId").filter(|id| identifier(id))?;
    if attr(disk, "fileRef")? != file_id {
        return None;
    }
    let capacity = attr(disk, "capacity")?.parse::<i64>().ok()?;
    let unit = capacity_unit(attr(disk, "capacityAllocationUnits").unwrap_or("byte"))?;
    let capacity = capacity.checked_mul(unit)?;
    let populated = optional_u64(attr(disk, "populatedSize"))?;
    let format = DiskFormat::parse(attr(disk, "format")?, file_name)?;
    (children.next().is_none()
        && empty(disk)
        && capacity > 0
        && populated.is_none_or(|size| size <= capacity as u64)
        && attr(disk, "parentRef").is_none())
    .then_some((id, capacity as u64, format))
}

fn capacity_unit(unit: &str) -> Option<i64> {
    if unit.trim() == "byte" {
        return Some(1);
    }
    let (unit, power) = unit.split_once('*')?;
    let (base, exponent) = power.split_once('^')?;
    if unit.trim() != "byte" {
        return None;
    }
    let base = base.trim().parse::<i64>().ok()?;
    let exponent = exponent.trim().parse::<u32>().ok()?;
    (base > 1).then_some(base.checked_pow(exponent)?)
}

fn read_networks(section: Element<'_>) -> Option<HashSet<&str>> {
    let mut names = HashSet::new();
    for network in section_body(section)? {
        if !network.has_tag_name((OVF, "Network"))
            || !names.insert(attr(network, "name").filter(|name| !name.trim().is_empty())?)
            || !optional_messages(elements(network)?, &["Description"])
        {
            return None;
        }
    }
    Some(names)
}

fn read_vm(vm: Element<'_>, disk: &str, networks: &HashSet<&str>) -> Option<()> {
    attr(vm, "id").filter(|id| !id.trim().is_empty())?;
    let mut children = section_body(vm)?;
    if take_optional(&mut children, "Name").is_some_and(|name| message(name).is_none()) {
        return None;
    }
    let mut seen = HashSet::new();
    for section in children {
        let tag = section.tag_name();
        if tag.namespace() != Some(OVF) || !seen.insert(tag.name()) {
            return None;
        }
        match tag.name() {
            "VirtualHardwareSection" => hardware::validate(section, disk, networks)?,
            "OperatingSystemSection" => {
                attr(section, "id")?.parse::<u16>().ok()?;
                if !optional_messages(section_body(section)?, &["Description"]) {
                    return None;
                }
            }
            "AnnotationSection" => {
                let mut body = section_body(section)?;
                message(take(&mut body, "Annotation")?)?;
                if body.next().is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    seen.contains("VirtualHardwareSection").then_some(())
}

fn attr<'a>(node: Element<'a>, name: &str) -> Option<&'a str> {
    node.attribute((OVF, name))
}

fn optional_u64(value: Option<&str>) -> Option<Option<u64>> {
    value.map_or(Some(None), |value| value.parse().ok().map(Some))
}

fn supported_xml_attributes(node: Element<'_>) -> bool {
    node.attributes().all(
        |attribute| match (attribute.namespace(), attribute.name()) {
            (Some(XML), "base") => false,
            (Some(XSI), name) => {
                node.parent().is_some_and(|parent| parent.is_root())
                    && matches!(name, "schemaLocation" | "noNamespaceSchemaLocation")
            }
            // DSP0243 §8.4 defines min, max and normal. Only normal is
            // regular hardware and this profile cannot apply range overrides.
            (Some(OVF), "bound") => {
                node.has_tag_name((OVF, "Item")) && attribute.value() == "normal"
            }
            (Some(OVF), "required") => matches!(attribute.value(), "true" | "false" | "1" | "0"),
            _ => true,
        },
    )
}

fn elements<'a>(
    node: Element<'a>,
) -> Option<std::iter::Peekable<impl Iterator<Item = Element<'a>> + use<'a>>> {
    node.children()
        .filter(Node::is_text)
        .all(|text| {
            text.text()
                .is_none_or(|text| text.trim_matches([' ', '\t', '\n', '\r']).is_empty())
        })
        .then(|| node.children().filter(Node::is_element).peekable())
}

fn take<'a>(
    nodes: &mut std::iter::Peekable<impl Iterator<Item = Element<'a>>>,
    name: &str,
) -> Option<Element<'a>> {
    nodes.next().filter(|node| node.has_tag_name((OVF, name)))
}

fn take_optional<'a>(
    nodes: &mut std::iter::Peekable<impl Iterator<Item = Element<'a>>>,
    name: &str,
) -> Option<Element<'a>> {
    if nodes
        .peek()
        .is_some_and(|node| node.has_tag_name((OVF, name)))
    {
        nodes.next()
    } else {
        None
    }
}

fn section_body<'a>(
    node: Element<'a>,
) -> Option<std::iter::Peekable<impl Iterator<Item = Element<'a>> + use<'a>>> {
    let mut children = elements(node)?;
    message(take(&mut children, "Info")?)?;
    Some(children)
}

fn message(node: Element<'_>) -> Option<&str> {
    // Concatenated text nodes could make the downstream XPath see a different value.
    let mut texts = node.children().filter(Node::is_text);
    let text = texts
        .next()
        .and_then(|text| text.text())
        .unwrap_or_default();
    (texts.next().is_none() && !node.children().any(|child| child.is_element())).then_some(text)
}

fn optional_messages<'a>(
    mut nodes: std::iter::Peekable<impl Iterator<Item = Element<'a>>>,
    names: &[&str],
) -> bool {
    names
        .iter()
        .all(|name| take_optional(&mut nodes, name).is_none_or(|node| message(node).is_some()))
        && nodes.next().is_none()
}

fn empty(node: Element<'_>) -> bool {
    elements(node).is_some_and(|mut children| children.next().is_none())
}

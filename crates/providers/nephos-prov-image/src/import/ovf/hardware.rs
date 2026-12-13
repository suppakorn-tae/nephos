//! Validates the OVF hardware section and its disk, controller and network references.

use std::collections::{HashMap, HashSet};

use super::{Element, attr, elements, empty, identifier, message, section_body, take_optional};

const RASD: &str =
    "http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData";
const VSSD: &str = "http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_VirtualSystemSettingData";
const VMWARE: &str = "http://www.vmware.com/schema/ovf";

pub(super) fn validate(section: Element<'_>, disk: &str, networks: &HashSet<&str>) -> Option<()> {
    let mut children = section_body(section)?;
    if let Some(system) = take_optional(&mut children, "System") {
        cim_fields(
            system,
            VSSD,
            &[
                "Caption",
                "Description",
                "ElementName",
                "InstanceID",
                "VirtualSystemIdentifier",
                "VirtualSystemType",
            ],
        )?;
    }
    let mut resources = HashMap::new();
    let mut parents = Vec::new();
    let mut controller = None;
    while let Some(item) = take_optional(&mut children, "Item") {
        let fields = cim_fields(
            item,
            RASD,
            &[
                "Address",
                "AddressOnParent",
                "AllocationUnits",
                "AutomaticAllocation",
                "AutomaticDeallocation",
                "Caption",
                "Connection",
                "ConsumerVisibility",
                "Description",
                "ElementName",
                "HostResource",
                "InstanceID",
                "Limit",
                "MappingBehavior",
                "OtherResourceType",
                "Parent",
                "PoolID",
                "Reservation",
                "ResourceSubType",
                "ResourceType",
                "VirtualQuantity",
                "VirtualQuantityUnits",
                "Weight",
            ],
        )?;
        let id = *fields.get("InstanceID").filter(|id| identifier(id))?;
        let kind: u16 = fields.get("ResourceType")?.parse().ok()?;
        if resources.insert(id, kind).is_some()
            || fields
                .get("Connection")
                .is_some_and(|name| !networks.contains(name))
        {
            return None;
        }
        let parent = fields.get("Parent").copied();
        if let Some(parent) = parent {
            parents.push((id, parent));
        }
        let host = fields.get("HostResource").copied();
        if kind == 17 {
            let host = host?;
            let reference = host.strip_prefix("ovf:").unwrap_or(host);
            if reference.strip_prefix("/disk/") != Some(disk) || controller.is_some() {
                return None;
            }
            fields.get("AddressOnParent")?.parse::<u32>().ok()?;
            controller = Some(parent?);
        } else if host.is_some() {
            return None;
        }
    }
    let mut vmware_keys = HashSet::new();
    for config in children {
        if !(config.has_tag_name((VMWARE, "Config"))
            || config.has_tag_name((VMWARE, "ExtraConfig")))
            || !empty(config)
        {
            return None;
        }
        let key = config.attribute((VMWARE, "key"))?;
        let value = config.attribute((VMWARE, "value"))?;
        if !vmware_keys.insert(key)
            || if key.eq_ignore_ascii_case("firmware") {
                !value.eq_ignore_ascii_case("bios")
            } else {
                !matches!(attr(config, "required"), Some("false" | "0"))
            }
        {
            return None;
        }
    }
    (matches!(resources.get(controller?), Some(5 | 6 | 20))
        && parents
            .iter()
            .all(|(id, parent)| id != parent && resources.contains_key(parent)))
    .then_some(())
}

fn cim_fields<'a>(
    node: Element<'a>,
    namespace: &str,
    allowed: &[&str],
) -> Option<HashMap<&'a str, &'a str>> {
    let mut fields = HashMap::new();
    let mut ordered = allowed.iter();
    for field in elements(node)? {
        let tag = field.tag_name();
        let value = message(field)?;
        if tag.namespace() != Some(namespace)
            || !ordered.any(|name| *name == tag.name())
            || !cim_value(tag.name(), value)
        {
            return None;
        }
        fields.insert(tag.name(), value);
    }
    fields
        .get("ElementName")
        .filter(|name| !name.trim().is_empty())?;
    fields
        .get("InstanceID")
        .filter(|id| !id.trim().is_empty())?;
    Some(fields)
}

fn cim_value(name: &str, value: &str) -> bool {
    match name {
        "VirtualQuantity" | "Reservation" | "Limit" => value.parse::<u64>().is_ok(),
        "Weight" => value.parse::<u32>().is_ok(),
        "ConsumerVisibility" | "MappingBehavior" => value.parse::<u16>().is_ok(),
        "AutomaticAllocation" | "AutomaticDeallocation" => {
            matches!(value, "true" | "false" | "0" | "1")
        }
        _ => true,
    }
}

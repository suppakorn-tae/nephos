//! Entity IDs. Every ID is a UUIDv7 (AD-09): time-ordered, sortable, and the
//! same value travels from the database to Proxmox tags and Cloudflare names.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

macro_rules! define_id {
    ($(#[$attr:meta])* $name:ident) => {
        $(#[$attr])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize, ToSchema)]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Creates a new, unique ID (UUIDv7, AD-09).
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing UUID. Pass only UUIDv7 (AD-09).
            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            /// The underlying UUID.
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl From<Uuid> for $name {
            fn from(uuid: Uuid) -> Self {
                Self::from_uuid(uuid)
            }
        }

        impl From<$name> for Uuid {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl AsRef<Uuid> for $name {
            fn as_ref(&self) -> &Uuid {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = crate::error::Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::from_str(s).map(Self).map_err(|_| crate::error::Error::InvalidId(s.to_owned()))
            }
        }
    };
}

define_id!(
    /// The identity of a resource (a row of `resources`). The same value is
    /// used as the Proxmox `nephos-uid` tag and the Cloudflare tunnel name
    /// suffix, so a retry always finds its own objects (ARC-03).
    ResourceId
);
define_id!(
    /// The identity of a project (a row of `projects`).
    ProjectId
);
define_id!(
    /// The identity of a user (a row of `users`).
    UserId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_ids_are_uuidv7() {
        for id in [
            ResourceId::new().as_uuid(),
            ProjectId::new().as_uuid(),
            UserId::new().as_uuid(),
        ] {
            assert_eq!(
                id.get_version().unwrap(),
                uuid::Version::SortRand,
                "expected v7 (UUIDv7)"
            );
        }
    }

    #[test]
    fn ids_are_sorted_by_creation_time() {
        let first = ResourceId::new();
        let second = ResourceId::new();
        assert!(first < second, "UUIDv7 must be time-ordered");
    }

    #[test]
    fn ids_round_trip_through_serde_and_str() {
        let id = ResourceId::new();
        let json = serde_json_round_trip(&id);
        let back: ResourceId = serde_json::from_str(&json).expect("parse");
        assert_eq!(id, back);

        let text = id.to_string();
        let parsed: ResourceId = text.parse().expect("parse");
        assert_eq!(id, parsed);
        assert!(Uuid::from_str("not-a-uuid").is_err());
        assert!("bogus".parse::<ResourceId>().is_err());
    }

    fn serde_json_round_trip<T: serde::Serialize>(value: &T) -> String {
        serde_json::to_string(value).expect("serialize")
    }
}

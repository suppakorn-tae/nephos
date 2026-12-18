//! The EVPN controller setting of the VPC provider (#1022).

/// Environment variable that names the cluster's EVPN controller.
pub const EVPN_CONTROLLER_VAR: &str = "NEPHOS_EVPN_CONTROLLER";

/// The controller used when [`EVPN_CONTROLLER_VAR`] is unset.
pub const DEFAULT_EVPN_CONTROLLER: &str = "evpn-controller-1";

/// The longest controller name accepted (the same bound `pve-client` applies).
const MAX_NAME_LEN: usize = 64;

/// The controller variable is set but not usable.
#[derive(Debug, thiserror::Error)]
#[error(
    "{EVPN_CONTROLLER_VAR} must be a controller name of 1 to {MAX_NAME_LEN} letters, digits, `-`, `_` or `.`, got {value:?}"
)]
pub struct InvalidController {
    /// The value as it was set.
    pub value: String,
}

/// Reads the EVPN controller name from the process environment.
///
/// # Errors
///
/// The variable is set to an empty, blank, too long or otherwise invalid
/// value (including a non-UTF-8 one). Unset is not an error: the default
/// applies.
pub fn evpn_controller_from_env() -> Result<String, InvalidController> {
    evpn_controller_from_lookup(|var| match std::env::var(var) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(value)) => Some(value.to_string_lossy().into()),
    })
}

/// Reads the EVPN controller name through `lookup`, which returns `None` for
/// an unset variable. An empty value is an error, not "unset", so a mistyped
/// compose line cannot silently fall back to the default controller.
pub fn evpn_controller_from_lookup(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, InvalidController> {
    let Some(value) = lookup(EVPN_CONTROLLER_VAR) else {
        return Ok(DEFAULT_EVPN_CONTROLLER.to_owned());
    };
    let valid = !value.is_empty()
        && value.len() <= MAX_NAME_LEN
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        Ok(value)
    } else {
        Err(InvalidController { value })
    }
}

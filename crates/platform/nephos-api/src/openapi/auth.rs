//! OpenAPI paths and schemas for authentication, profiles, and SSH keys.

use utoipa::OpenApi;

#[derive(OpenApi)]
#[openapi(
    paths(
        crate::auth::login,
        crate::auth::login_totp,
        crate::auth::logout,
        crate::auth::me,
        crate::auth::change_password,
        crate::auth::tokens::list_tokens,
        crate::auth::tokens::create_token,
        crate::auth::tokens::revoke_token,
        crate::auth::totp_profile::totp_status,
        crate::auth::totp_profile::enrol_totp,
        crate::auth::totp_profile::confirm_totp,
        crate::auth::totp_profile::disable_totp,
        crate::auth::list_users,
        crate::auth::create_user,
        crate::auth::update_user,
        crate::auth::reset_password,
        crate::auth::reset_totp,
        crate::auth::oidc::list_providers,
        crate::auth::oidc::create_provider,
        crate::auth::oidc::update_provider,
        crate::auth::oidc::delete_provider,
        crate::auth::oidc::authorize,
        crate::auth::oidc::callback,
        crate::ssh_keys::add_ssh_key,
        crate::ssh_keys::generate_ssh_key,
        crate::ssh_keys::list_ssh_keys,
        crate::ssh_keys::remove_ssh_key,
        crate::profile::update_profile,
    ),
    components(schemas(
        crate::auth::TotpLoginRequest,
        crate::auth::TotpRequired,
        crate::auth::tokens::ApiTokenView,
        crate::auth::tokens::CreateTokenRequest,
        crate::auth::tokens::CreateTokenResponse,
        crate::auth::totp_profile::TotpStatusView,
        crate::auth::totp_profile::EnrolTotpRequest,
        crate::auth::totp_profile::EnrolTotpResponse,
        crate::auth::totp_profile::ConfirmTotpRequest,
        crate::auth::totp_profile::ConfirmTotpResponse,
        crate::auth::totp_profile::DisableTotpRequest,
        crate::auth::oidc::ProviderView,
        crate::ssh_keys::AddSshKeyRequest,
        crate::ssh_keys::GenerateSshKeyResponse,
        crate::ssh_keys::SshKeyView,
        crate::profile::ProfileView,
        crate::profile::UpdateProfileRequest,
        nephos_store::users::ThemeMode,
    ))
)]
pub(super) struct AuthApi;

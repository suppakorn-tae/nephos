<!-- Explains how Nephos grants access, signs users in, and protects credentials. -->
# Identity and access

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

## Users and roles

Local accounts sign in with a username and password. Administrators can create
and disable accounts and reset passwords. A user's role applies to one
[project](projects.md) at a time.

| Role | Access |
| --- | --- |
| **Owner** | Read and change project resources, manage membership, and delete the project. |
| **Member** | Read, create, change, and delete project resources. |
| **Viewer** | Read project resources. Opening a Virtual Machine console requires Member or Owner access. |

Users see the projects they belong to. The account's administrator flag grants
access to Administration and Owner access to every project. See
[Members, roles and quotas](../user/members.md).

## Sessions and sign-in

On a fresh installation, the server creates the first local administrator from
`NEPHOS_BOOTSTRAP_ADMIN` and prints the initial password once. After a successful
sign-in, Nephos sets a secure, HTTP-only browser session cookie.

Administrators can configure OpenID Connect (OIDC) providers for sign-in. Group
mappings grant project roles when users sign in through that provider. The
highest role from a manual grant or group mapping determines project access.
See [Administration](../user/administration.md#sign-in-providers).

Local accounts can enable TOTP. Once enrolled, password sign-in requires an
authenticator code or a one-time recovery code before Nephos starts the session.

## API access

Personal API tokens authenticate scripts as the user who created them, with
that user's current project roles and administrator rights. Use them as bearer
tokens until they expire or you revoke them. Nephos shows the token value once,
at creation. See [Profile and tokens](../user/profile.md) for tokens and TOTP.

## Secrets

Nephos encrypts integration credentials such as Proxmox tokens and OIDC client
secrets at rest ([NFR-02](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#quality-targets)).
The master key file holds the version-1 keyring. Nephos encrypts new secrets
with the active key and decrypts stored secrets with the key that encrypted
them. Back up the full keyring separately from the database dump. Losing the
master key file and its backup makes the stored secrets unrecoverable. See
[Control-plane backup and restore](../operations/backup-restore.md).

## Private by default

Keep the dashboard reachable only from the LAN or tailnet. Users need network
access before they can sign in. See the
[private dashboard access path](networking.md#private-dashboard).
Public dashboard mode is planned and off
([EP-01–EP-05](https://github.com/suppakorn-tae/nephos/blob/main/docs/requirements.md#reaching-the-panel-private-by-default)).
Never commit secrets, including the master key file.

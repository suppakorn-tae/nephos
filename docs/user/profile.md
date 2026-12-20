<!-- Guide to the Profile and API tokens pages: personal tokens, SSH keys, two-factor enrolment and password change. -->
# Profile and tokens

**Profile** (`/profile`) holds your account preferences, SSH keys and security
settings. **API tokens** (`/profile/tokens`) manages personal tokens for
scripts. Open Profile from the user menu in the top bar.

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full
    installation checklist on real hardware has not been verified end to end.

The Profile page has **Preferences** and **SSH Keys** tabs, with a **Security**
section below. Preferences sets your first and last name, time zone and theme.
The **API tokens** link at the top opens the Tokens page.

## API tokens

Open **Profile** → **API tokens** (`/profile/tokens`). The table has **Name**,
**Created**, **Expires**, **Last used**, **Status** and **Actions**. **Last
used** is **Never** until the token is used. **Status** is **Active**,
**Expired** or **Revoked**; only an **Active** row has **Revoke**.

### Create a token

1. Choose **Create token**. Enter a **Name** of 1–64 characters and choose an
    **Expiry** of 7, 30, 90 or 365 days. Choose **Create token**.

    Expected result: The **API token created** dialog shows the token. This is
    the only time it is shown; the list cannot retrieve it again. The API
    accepts an expiry of 1 to 365 days.

2. Choose **Copy** and store the token securely, then choose **Done**.

    Expected result: The token appears in the list as **Active**. A name already
    used by one of your tokens is refused.

### What a token can do

A token acts as you. It has the same project roles and administrator rights as
the user who created it, not a narrower scope. Send it as a bearer token on API
requests. Anyone who has it can act as you until it expires or you revoke it,
so store it like a password.

Some actions need a browser session and refuse a bearer token with `403`:
listing, creating and revoking API tokens, enrolling or disabling an
authenticator, and changing your password. When your account has an
authenticator enabled, creating a token also needs a session that signed in
with an authenticator code; a session signed in with a recovery code is
refused.

### Revoke a token

1. On an **Active** row, choose **Revoke**.
2. Confirm in **Revoke API token**. Scripts using the token lose access.

Expected result: The row's status becomes **Revoked** and it stays in the list.
Revoked and expired tokens cannot be restored; create a new token instead.

## SSH keys

Open **Profile** and choose the **SSH Keys** tab. Each saved key shows its
**Name**, the start of its public key and its SHA-256 fingerprint. Use the copy
control to copy the public key, or the delete control to remove it.

### Add a key

1. Choose **Add key**. Enter a **Name** and paste the complete OpenSSH public
    key into **Public key**. Choose **Add key**.

    Expected result: The key appears in the list. A name already used on your
    profile, or a key already on your profile, is refused.

### Generate a key pair

1. Choose **Generate**. The dialog says it creates a new ed25519 key pair and
    shows the private key once. Choose **Generate**.

    Expected result: The dialog shows the public key, the private key and the
    fingerprint. Copy the private key now; it is never stored and cannot be
    retrieved again. The generated public key is not added to the saved list;
    use **Add key** if you want to keep it there.

### Delete a key

1. Choose the delete control on a key row. Confirm in **Delete SSH key**.

    Expected result: The key is removed from your profile. Deletion cannot be
    undone. A Virtual Machine created with the key keeps the public key it was
    given at creation.

### Keys on a new Virtual Machine

Saved profile keys are choices on the **Create Virtual Machine** page, not
something that applies to existing machines. In the **Login** section, the
**Saved keys** tab lists your profile keys; select the ones to place. The
[Login step of Your first Virtual Machine](quickstart.md) covers the same
section.

The selected public keys are passed to the guest through cloud-init for the
image's default user. They are written when the machine is created. The keys
are fixed at creation: changing your profile keys later does not add or remove
keys on a machine that already exists.

A **Basic** image only confirms that the console works. Cloud-init and the
guest agent were not confirmed by its test boot, so SSH keys may not be applied.
A working guest SSH service, a network path and firewall rules are still
needed; see [Your first Virtual Machine](quickstart.md).

Adding another project member's saved keys on the create page is **not
available yet**. The console uses only your own saved keys and keys you paste
for that machine. Changing an existing machine's login keys from the console
is **not available yet**.

## Two-factor (TOTP)

The **Security** section on **Profile** manages an authenticator app for your
own account. The badge reads **Authenticator on** or **Authenticator off**. An
account without a local password cannot enrol; the section says authenticator
apps are not available for that account.

### Enrol

1. Choose **Set up authenticator…**, enter your **Current password** and choose
    **Start enrolment**. If the account is marked to change its password first,
    the request is refused.

    Expected result: The dialog shows a QR code, plus **Issuer**, **Account**
    and **Key** for manual entry. The enrolment expires after 10 minutes; start
    again for a new code.

2. Scan the QR code with an authenticator app, or enter the key manually. Enter
    the six-digit **Code from your authenticator app** and choose **Confirm and
    enable**.

    Expected result: **Authenticator app enabled.** The dialog lists ten
    recovery codes. They are shown once and are the only way to sign in if you
    lose the device; they are for signing in only. Confirming also rotates the
    current session, ends your other sessions and revokes your API tokens.

3. Choose **Copy all** to save the recovery codes, then choose **I've saved my
    codes**.

    Expected result: The **Security** badge reads **Authenticator on**.

### Disable

1. Choose **Disable authenticator…**. Enter your **Current password** and a
    fresh **Code from your authenticator app**. Choose **Disable**.

    Expected result: The factor is off and you are signed out. Every session and
    API token ends. A recovery code cannot disable the factor.

### Administrator reset

An administrator clears the factor on **Administration** → **Users** with
**Reset TOTP**. The action is offered for local accounts and needs confirmation.
It clears the factor and any pending enrolment, ends the account's active
sessions and personal API tokens, and lets the user enrol a new authenticator.
Resetting a password is a separate action on the same page. The Administration
guide is **not available yet**.

### Sign-in with TOTP

When the factor is on, sign-in has two steps. At `/sign-in`, enter the username
and password. `POST /api/auth/login` answers `202` with a pending challenge and
sets only the pending two-factor cookie, not a session. The page says that the
password was correct and asks for the next factor.

Choose **Authenticator code** or **Recovery code**, enter it, and choose
**Verify and sign in**. The page sends exactly one factor to
`POST /api/auth/login/totp` with the pending cookie. A correct factor answers
`200` and sets the session cookie.

Expected result: The session starts only after the second factor succeeds. A
wrong or reused factor is refused, an expired pending challenge asks you to
start over, and the pending cookie is cleared. A bearer API token cannot
complete a pending sign-in. A recovery code works once; a session signed in
with one cannot create API tokens until you sign in with an authenticator code.

## Password

`POST /api/auth/password` changes your own password. It takes `current` and
`new`. The current password must be correct, the new one must be 12 to 1024
characters and different from the current one, and the request needs a browser
session rather than an API token. On success it answers `204`; every other
session and API token ends, the session making the change stays signed in, and
`must_change` is cleared. An account without a local password is refused; an
administrator can set one.

The console has no password-change form yet, so changing your own password
through the browser is **not available yet**. Use the endpoint with a signed-in
browser session until the form is shipped. An administrator resets another
account's password on **Administration** → **Users** with the separate **Reset**
action; the new password is shown once and that account's sessions and API
tokens end.

## Related guides

- [Your first Virtual Machine](quickstart.md) — the Login step and guest SSH
  requirements.
- [The dashboard](dashboard.md) — the user menu, theme and the Administration
  entry.
- [Members, roles and quotas](members.md) — the project roles a token inherits
  from its owner.
- The API guide is **not available yet**; it will cover the API endpoints,
  bearer tokens and request bodies.

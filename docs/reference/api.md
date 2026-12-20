<!-- Explains how to authenticate to the public API, submit changes, and read their results. -->
# API guide

!!! warning "Test release"
    Nephos is a first test release: use it in a disposable lab. The full installation checklist on real hardware has not been verified end to end.

## Base URL and routing

The dashboard and API share the HTTPS origin set by `NEPHOS_DOMAIN`, for
example `https://cloud.example.com`. Caddy sends only `/api/*` and `/console/*`
to the Nephos server. The server's `/healthz` and `/readyz` endpoints stay
internal.

## Authentication

The OpenAPI contract declares two authentication schemes, `sessionCookie`
and `bearerToken`.

- **Session cookie.** Send a local username and password to
  `POST /api/auth/login`. A `200` sets the `__Host-nephos` session cookie.
  If the account uses TOTP, `202` sets a pending cookie. Send that cookie and
  exactly one of `code` or `recovery_code` to `POST /api/auth/login/totp`.
  A successful verification sets the session cookie. Use the session cookie
  on subsequent requests.
- **Personal API token.** In the dashboard, open **Profile** → **API tokens**
  → **Create token**. Copy the token when Nephos displays it at creation,
  the only time you can see its value. Send it as
  `Authorization: Bearer <token>`. The token carries your current project
  roles and administrator rights. See [Profile and tokens](../user/profile.md#api-tokens)
  for creation requirements and session-only actions.

For browser sign-in through a configured OpenID Connect (OIDC) provider, see
[Identity and access](../concepts/identity.md#sessions-and-sign-in).

## Resources and operations

`GET /api/projects/{id}/{kind}` lists a project's resources of one kind.
Resource writes that queue work return `202` with an `operation_id`. A
rename-only update returns a null `operation_id`. When Nephos accepts a change,
it saves the request and queues the work. A worker applies it later.

Poll `GET /api/operations/{id}` with the operation ID. Read `status` and
`steps` for progress. If the operation fails, check `error_message` and
`error_hint` for the cause and what to do next. See
[Provisioning and reconciliation](../concepts/provisioning.md) for the
lifecycle and the [runbook](../operations/runbook.md#operation-stuck-or-retrying)
for stuck operations.

## Errors

Where a response references `ErrorView`, the JSON body has one field,
`error`, a string describing the problem. Check the response for the specific
endpoint before parsing the body. For example, the project quota endpoint
documents a plain-text `422`.

| HTTP status | When to expect it |
| --- | --- |
| `400` | The request is unusable, for example because a required value is missing. |
| `401` | The request lacks valid credentials. |
| `403` | The caller lacks the required permission or the action requires a browser session. |
| `404` | The target is missing or hidden from the caller, or the resource kind is unknown. |
| `408` | Receiving or admitting an image upload timed out. |
| `409` | The request conflicts with current state, for example because the name is taken. |
| `413` | The request body exceeds the endpoint's size limit. |
| `415` | The endpoint does not accept the request's content type. |
| `422` | Validation refused the request, for example because the resource specification is invalid. |
| `429` | Too many sign-in attempts. Wait as directed by `Retry-After`. |
| `500` | The server could not complete the request, for example because a database write failed. |
| `501` | The server does not support the requested change for this resource kind yet. |
| `502` | An upstream service failed or returned an unexpected response. |
| `503` | A dependency is unavailable or the requested integration is unconfigured. |
| `504` | The endpoint stopped waiting for a Proxmox task that is still running. |

## Examples

1. **Sign in and list projects.** Set `base_url` to your dashboard origin and
    replace the example local credentials. If sign-in returns `202`, complete
    the TOTP step above with the same cookie jar. Pass the jar to curl with both
    `-b` and `-c` so it sends the pending cookie and saves the session cookie.

    ```sh
    base_url=https://cloud.example.com
    cookie_jar=$(mktemp)
    curl -sS --fail-with-body -c "$cookie_jar" -w '\nHTTP %{http_code}\n' \
      --json '{"username":"admin","password":"example-password"}' \
      "$base_url/api/auth/login"

    # Run after sign-in returns HTTP 200.
    curl -sS --fail-with-body -b "$cookie_jar" "$base_url/api/projects"
    ```

    **Expected result.** The list contains the projects you can access.
    Save the chosen project's `id` as `project_id`. Delete the cookie jar when
    you finish using the session.

2. **Create a Virtual Machine.** Set `NEPHOS_TOKEN` to a personal token with
    write access to that project. Save a JSON object as
    `virtual-machine-spec.json` with the image build, subnet, CPU count, memory
    in MiB, boot disk size in GiB, boot storage class and image login user.
    Use the [specification in the server source](https://github.com/suppakorn-tae/nephos/blob/main/crates/providers/nephos-prov-vm/src/spec.rs#L154)
    or copy the `spec` object from a dashboard create request in your lab.
    The OpenAPI `WriteResourceRequest` wraps that object in `spec` alongside
    `name`.

    ```sh
    jq '{name: "example", spec: .}' virtual-machine-spec.json |
      curl -sS --fail-with-body -H "Authorization: Bearer $NEPHOS_TOKEN" \
        --json @- "$base_url/api/projects/$project_id/vm"
    ```

    **Expected result.** Nephos returns `202` with `resource_id` and
    `operation_id`. Save the latter as `operation_id`.

3. **Poll the operation.** Repeat the request while the operation is queued,
    running, or waiting.

    ```sh
    curl -sS --fail-with-body -H "Authorization: Bearer $NEPHOS_TOKEN" \
      "$base_url/api/operations/$operation_id"
    ```

    **Expected result.** The response shows the steps recorded so far.
    Provisioning completed successfully when `status` is `succeeded`.

## Machine-readable contract

See [`openapi/nephos.json`](https://github.com/suppakorn-tae/nephos/blob/main/openapi/nephos.json)
for the generated paths, request schemas and responses.

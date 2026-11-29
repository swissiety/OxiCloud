# =============================================================
# OxiCloud — file version history (Phase 2: service + REST)
# =============================================================
# docs/plan/file-versioning.md. Capture runs in the database
# (`trg_files_capture_version`), so every write below goes through the
# NextCloud WebDAV surface on purpose: a version must appear for a write
# that never touched the version code in Rust.
#
# Pins, each one a regression this suite exists to catch:
#   * Default OFF: with the seeded (disabled) global rule, an overwrite
#     captures nothing. An upgrade must not start billing history.
#   * A folder-scoped rule turns capture on for that subtree only. The
#     suite never enables the GLOBAL rule, so no other scenario in the
#     shared database sees capture switched on.
#   * The version holds the SUPERSEDED bytes with their real size.
#   * Restore is a new write: the current content becomes a version, so
#     a restore is itself undoable.
#   * A version of a file the caller cannot see is 404, never 403, on
#     every verb (anti-enumeration).
#   * Tags are scoped to their version: a tag id is not addressable
#     through another version's URL.
#   * Explicit delete (one version, whole history) is immediate.
#   * An enabled rule with every condition off is the OFF switch.
#
# Self-contained: own folder, rule, app password and outsider user, all
# removed in teardown.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Setup
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
jwt: jsonpath "$.access_token"


POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "label": "file_versioning" }

HTTP 200
[Captures]
nc_username: jsonpath "$.username"
nc_password: jsonpath "$.password"
ap_id:       jsonpath "$.id"


POST {{base_url}}/api/folders
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "name": "ver-hurl" }

HTTP 201
[Captures]
folder_id: jsonpath "$.id"


PUT {{base_url}}/remote.php/dav/files/{{username}}/ver-hurl/doc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
```
alpha content
```

HTTP 201


GET {{base_url}}/api/folders/{{folder_id}}/resources?limit=50&resource_types=file
Authorization: Bearer {{jwt}}

HTTP 200
[Captures]
file_id: jsonpath "$.items[0].resource.id"
[Asserts]
jsonpath "$.items" count == 1


# ═════════════════════════════════════════════════════════════
# 1. Default OFF — the seeded global rule is disabled
# ═════════════════════════════════════════════════════════════
GET {{base_url}}/api/files/{{file_id}}/versions/status
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.enabled" == false


PUT {{base_url}}/remote.php/dav/files/{{username}}/ver-hurl/doc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
```
bravo content, longer than alpha
```

HTTP 204


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 0
jsonpath "$.next_cursor" not exists


# ═════════════════════════════════════════════════════════════
# 2. Folder-scoped rule turns capture on for this subtree
# ═════════════════════════════════════════════════════════════
PUT {{base_url}}/api/admin/versioning/snapshot-rules
Authorization: Bearer {{jwt}}
Content-Type: application/json
{
  "folder_id": "{{folder_id}}",
  "snap_on_every_write": true,
  "enabled": true
}

HTTP 200
[Captures]
rule_id: jsonpath "$.id"
[Asserts]
jsonpath "$.folder_id" == "{{folder_id}}"
jsonpath "$.drive_id" == null
jsonpath "$.enabled" == true


# Both scopes at once is refused up front (400), not left to the table
# CHECK (which would surface as a 500).
PUT {{base_url}}/api/admin/versioning/snapshot-rules
Authorization: Bearer {{jwt}}
Content-Type: application/json
{
  "folder_id": "{{folder_id}}",
  "drive_id": "{{folder_id}}",
  "snap_on_every_write": true,
  "enabled": true
}

HTTP 400


GET {{base_url}}/api/files/{{file_id}}/versions/status
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.enabled" == true
jsonpath "$.rule.id" == "{{rule_id}}"


PUT {{base_url}}/remote.php/dav/files/{{username}}/ver-hurl/doc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
```
charlie
```

HTTP 204


# The version is the SUPERSEDED content (bravo), with its real size.
GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].version_num" == 1
jsonpath "$.items[0].file_id" == "{{file_id}}"
jsonpath "$.items[0].size" > 7
jsonpath "$.items[0].mime_type" startsWith "text/plain"
jsonpath "$.items[0].label" == null
# The content hash is a dedup capability and must not reach readers.
jsonpath "$.items[0].blob_hash" not exists


GET {{base_url}}/api/files/{{file_id}}/versions/1/content
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
header "Content-Type" startsWith "text/plain"
header "Content-Disposition" contains "doc.txt"
header "Cache-Control" contains "no-store"
body contains "bravo content, longer than alpha"
body not contains "charlie"


# ═════════════════════════════════════════════════════════════
# 3. Label
# ═════════════════════════════════════════════════════════════
PUT {{base_url}}/api/files/{{file_id}}/versions/1/label
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "label": "  before charlie  " }

HTTP 204


GET {{base_url}}/api/files/{{file_id}}/versions/1
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.label" == "before charlie"


PUT {{base_url}}/api/files/{{file_id}}/versions/1/label
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "label": "   " }

HTTP 204


GET {{base_url}}/api/files/{{file_id}}/versions/1
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.label" == null


PUT {{base_url}}/api/files/{{file_id}}/versions/99/label
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "label": "nope" }

HTTP 404


# ═════════════════════════════════════════════════════════════
# 4. Tags
# ═════════════════════════════════════════════════════════════
POST {{base_url}}/api/files/{{file_id}}/versions/1/tags
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "name": "keep" }

HTTP 201
[Captures]
tag_id: jsonpath "$.id"
[Asserts]
jsonpath "$.name" == "keep"
jsonpath "$.expires_at" == null
jsonpath "$.is_active" == true


POST {{base_url}}/api/files/{{file_id}}/versions/1/tags
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "name": "keep" }

HTTP 409


POST {{base_url}}/api/files/{{file_id}}/versions/1/tags
Authorization: Bearer {{jwt}}
Content-Type: application/json
{ "name": "stale", "expires_at": "2001-01-01T00:00:00Z" }

HTTP 400


GET {{base_url}}/api/files/{{file_id}}/versions/1/tags
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$" count == 1
jsonpath "$[0].id" == "{{tag_id}}"


# ═════════════════════════════════════════════════════════════
# 5. Restore — a new write, so the current content is kept too
# ═════════════════════════════════════════════════════════════
POST {{base_url}}/api/files/{{file_id}}/versions/1/restore
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.id" == "{{file_id}}"


GET {{base_url}}/api/files/{{file_id}}
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
body contains "bravo content, longer than alpha"


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 2
jsonpath "$.items[0].version_num" == 2
jsonpath "$.items[1].version_num" == 1


# The pre-restore content (charlie) is version 2: the restore is undoable.
GET {{base_url}}/api/files/{{file_id}}/versions/2/content
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
body contains "charlie"


# Pagination: newest first, keyset on version_num.
GET {{base_url}}/api/files/{{file_id}}/versions?limit=1
Authorization: Bearer {{jwt}}

HTTP 200
[Captures]
page2: jsonpath "$.next_cursor"
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].version_num" == 2
jsonpath "$.next_cursor" isString


GET {{base_url}}/api/files/{{file_id}}/versions?limit=1&cursor={{page2}}
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].version_num" == 1
jsonpath "$.next_cursor" not exists


# A tag is addressable only through its own version's URL.
DELETE {{base_url}}/api/files/{{file_id}}/versions/2/tags/{{tag_id}}
Authorization: Bearer {{jwt}}

HTTP 404


# ═════════════════════════════════════════════════════════════
# 6. Outsider — 404 on every verb, 403 on the admin surface
# ═════════════════════════════════════════════════════════════
POST {{base_url}}/api/admin/users
Authorization: Bearer {{jwt}}
Content-Type: application/json
{
  "username": "ver-outsider",
  "password": "VerOutsider1!",
  "email":    "ver-outsider@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
outsider_id: jsonpath "$.user.id"


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "ver-outsider", "password": "VerOutsider1!" }

HTTP 200
[Captures]
outsider_jwt: jsonpath "$.access_token"


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{outsider_jwt}}

HTTP 404


GET {{base_url}}/api/files/{{file_id}}/versions/1/content
Authorization: Bearer {{outsider_jwt}}

HTTP 404


POST {{base_url}}/api/files/{{file_id}}/versions/1/restore
Authorization: Bearer {{outsider_jwt}}

HTTP 404


DELETE {{base_url}}/api/files/{{file_id}}/versions/1
Authorization: Bearer {{outsider_jwt}}

HTTP 404


DELETE {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{outsider_jwt}}

HTTP 404


GET {{base_url}}/api/admin/versioning/snapshot-rules
Authorization: Bearer {{outsider_jwt}}

HTTP 403


# The outsider's refused calls changed nothing.
GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 2


# ═════════════════════════════════════════════════════════════
# 7. Permanent delete — one version, then the whole history
# ═════════════════════════════════════════════════════════════
# A tag pins against RETENTION, not against an explicit delete.
DELETE {{base_url}}/api/files/{{file_id}}/versions/1
Authorization: Bearer {{jwt}}

HTTP 204


GET {{base_url}}/api/files/{{file_id}}/versions/1
Authorization: Bearer {{jwt}}

HTTP 404


DELETE {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.deleted" == 1


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 0


# Numbering continues from the history's maximum; with the history empty
# it restarts at 1. (Pinned so a change to that rule is a deliberate one.)
PUT {{base_url}}/remote.php/dav/files/{{username}}/ver-hurl/doc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
```
delta
```

HTTP 204


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].version_num" == 1


# ═════════════════════════════════════════════════════════════
# 8. OFF switch — enabled rule, every condition off
# ═════════════════════════════════════════════════════════════
PUT {{base_url}}/api/admin/versioning/snapshot-rules
Authorization: Bearer {{jwt}}
Content-Type: application/json
{
  "folder_id": "{{folder_id}}",
  "snap_on_every_write": false,
  "snap_on_user_change": false,
  "enabled": true
}

HTTP 200
[Asserts]
jsonpath "$.id" == "{{rule_id}}"


GET {{base_url}}/api/files/{{file_id}}/versions/status
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.enabled" == false
jsonpath "$.rule.id" == "{{rule_id}}"


PUT {{base_url}}/remote.php/dav/files/{{username}}/ver-hurl/doc.txt
Content-Type: text/plain
[BasicAuth]
{{nc_username}}: {{nc_password}}
```
echo
```

HTTP 204


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1


# ═════════════════════════════════════════════════════════════
# Teardown
# ═════════════════════════════════════════════════════════════
# Trash keeps history, so drop it first: a leftover version would stay
# billed to the admin's drive for every later scenario.
DELETE {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{jwt}}

HTTP 200
[Asserts]
jsonpath "$.deleted" == 1


DELETE {{base_url}}/api/admin/versioning/snapshot-rules/{{rule_id}}
Authorization: Bearer {{jwt}}

HTTP 204


DELETE {{base_url}}/api/admin/versioning/snapshot-rules/{{rule_id}}
Authorization: Bearer {{jwt}}

HTTP 404


DELETE {{base_url}}/api/admin/users/{{outsider_id}}
Authorization: Bearer {{jwt}}

HTTP 200


DELETE {{base_url}}/api/folders/{{folder_id}}
Authorization: Bearer {{jwt}}

HTTP 204


DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{jwt}}

HTTP 200

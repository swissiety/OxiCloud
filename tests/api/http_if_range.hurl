# =============================================================
# OxiCloud — If-Range (RFC 7233 §3.2) on every ranged download
# =============================================================
# Regression pin: `If-Range` was ignored everywhere. A client resuming a
# download sends `Range: bytes=N-` with `If-Range: <etag it started
# with>`. When the file had changed meanwhile, the server still answered
# 206 with a slice of the NEW content, which the client appended to the
# OLD bytes it already held — a silently corrupt file. The range must be
# dropped and the full 200 representation served instead. All ranged
# paths now go through `range_requests::effective_range`.
#
# Coverage, on /webdav, /remote.php/dav/files and GET /api/files/{id}:
#   1. Matching If-Range → 206 (the range still applies).
#   2. Stale If-Range → 200 with the full body.
#   3. Weak `W/` form of the current tag → 200 (strong compare required).
#   4. Date-form If-Range → 200 (we compare ETags only; full body is the
#      safe fallback §3.2 permits).
# External-mount files are pinned in external_mounts_webdav.hurl.
#
# Self-contained: own folder and app password, cleared before seeding
# and removed at the end.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Setup
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
token: jsonpath "$.access_token"


POST {{base_url}}/api/auth/app-passwords
Authorization: Bearer {{token}}
Content-Type: application/json
{ "label": "http_if_range" }

HTTP 200
[Captures]
nc_username: jsonpath "$.username"
nc_password: jsonpath "$.password"
ap_id:       jsonpath "$.id"


# Clear a folder leaked by an earlier failed run (404 when clean).
DELETE {{base_url}}/webdav/if-range-probe
Authorization: Bearer {{token}}

HTTP *


GET {{base_url}}/api/folders
Authorization: Bearer {{token}}

HTTP 200
[Captures]
home_folder_id: jsonpath "$[0].id"


POST {{base_url}}/api/folders
Authorization: Bearer {{token}}
Content-Type: application/json
{ "name": "if-range-probe", "parent_id": "{{home_folder_id}}" }

HTTP 201
[Captures]
probe_folder_id: jsonpath "$.id"


# 32 bytes: "Hello from OxiCloud Hurl tests.\n"
POST {{base_url}}/api/files/upload
Authorization: Bearer {{token}}
[MultipartFormData]
folder_id: {{probe_folder_id}}
file: file,fixtures/hello.txt; text/plain

HTTP 201
[Captures]
file_id: jsonpath "$.id"


HEAD {{base_url}}/webdav/if-range-probe/hello.txt
Authorization: Bearer {{token}}

HTTP 200
[Captures]
etag: header "ETag"


# =============================================================
# /webdav
# =============================================================

# 1. Matching If-Range → 206.
GET {{base_url}}/webdav/if-range-probe/hello.txt
Authorization: Bearer {{token}}
Range: bytes=0-4
If-Range: {{etag}}

HTTP 206
[Asserts]
header "Content-Range" == "bytes 0-4/32"
body == "Hello"


# 2. Stale If-Range → 200, full body.
GET {{base_url}}/webdav/if-range-probe/hello.txt
Authorization: Bearer {{token}}
Range: bytes=0-4
If-Range: "stale-etag"

HTTP 200
[Asserts]
header "Content-Range" not exists
body == "Hello from OxiCloud Hurl tests.\n"


# 3. Weak form of the current tag → 200.
GET {{base_url}}/webdav/if-range-probe/hello.txt
Authorization: Bearer {{token}}
Range: bytes=0-4
If-Range: W/{{etag}}

HTTP 200
[Asserts]
body == "Hello from OxiCloud Hurl tests.\n"


# 4. Date-form If-Range → 200.
GET {{base_url}}/webdav/if-range-probe/hello.txt
Authorization: Bearer {{token}}
Range: bytes=0-4
If-Range: Wed, 21 Oct 2015 07:28:00 GMT

HTTP 200
[Asserts]
body == "Hello from OxiCloud Hurl tests.\n"


# =============================================================
# /remote.php/dav/files — the NextCloud sync clients
# =============================================================

GET {{base_url}}/remote.php/dav/files/{{username}}/if-range-probe/hello.txt
Range: bytes=0-4
If-Range: {{etag}}
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 206
[Asserts]
body == "Hello"


GET {{base_url}}/remote.php/dav/files/{{username}}/if-range-probe/hello.txt
Range: bytes=0-4
If-Range: "stale-etag"
[BasicAuth]
{{nc_username}}: {{nc_password}}

HTTP 200
[Asserts]
header "Content-Range" not exists
body == "Hello from OxiCloud Hurl tests.\n"


# =============================================================
# GET /api/files/{id} — the REST download the SPA uses
# =============================================================

GET {{base_url}}/api/files/{{file_id}}
Authorization: Bearer {{token}}
Range: bytes=0-4
If-Range: {{etag}}

HTTP 206
[Asserts]
body == "Hello"


GET {{base_url}}/api/files/{{file_id}}
Authorization: Bearer {{token}}
Range: bytes=0-4
If-Range: "stale-etag"

HTTP 200
[Asserts]
header "Content-Range" not exists
body == "Hello from OxiCloud Hurl tests.\n"


# ─────────────────────────────────────────────────────────────
# Teardown
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/webdav/if-range-probe
Authorization: Bearer {{token}}

HTTP 204


DELETE {{base_url}}/api/auth/app-passwords/{{ap_id}}
Authorization: Bearer {{token}}

HTTP 200

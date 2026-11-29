# =============================================================
# OxiCloud — file versions count against quota, and never exceed it
# =============================================================
# docs/plan/file-versioning.md § "overwrite quota under capture".
#
# Regression this pins: with a snapshot rule capturing, an overwrite of
# the SAME size has a growth of 0, so the pre-checks let it through. But
# the superseded bytes stay billed as a version, so the real delta is
# +new_size and the user went over quota. Twice over:
#
#   A. The overwrite pre-checks (`PUT /api/files/{id}/content`, delta
#      update, `update_file_content_by_id_with_perms`) counted
#      `new_size - old_size`, not the bytes a capture keeps billed.
#   B. The capture trigger billed only `drives.used_bytes`. The user
#      envelope (`auth.users.storage_used_bytes`, which a personal drive's
#      quota reads) only learned about version bytes on the next
#      reconciliation sweep, so even a correct pre-check read a stale
#      number.
#
# 400-byte fixtures under a 1000-byte envelope: one capture fits
# (400 + 400 = 800), a second does not (1200).
#
# Self-contained: own user, folder and rule, removed in teardown.
# =============================================================


# ─────────────────────────────────────────────────────────────
# Setup
# ─────────────────────────────────────────────────────────────
POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "{{username}}", "password": "{{password}}" }

HTTP 200
[Captures]
admin_jwt: jsonpath "$.access_token"


POST {{base_url}}/api/admin/users
Authorization: Bearer {{admin_jwt}}
Content-Type: application/json
{
  "username": "vq-owner",
  "password": "VqOwnerPwd1!",
  "email":    "vq-owner@example.com",
  "role":     "user"
}

HTTP 201
[Captures]
owner_id: jsonpath "$.user.id"


PUT {{base_url}}/api/admin/users/{{owner_id}}/quota
Authorization: Bearer {{admin_jwt}}
Content-Type: application/json
{ "quota_bytes": 1000 }

HTTP 200


POST {{base_url}}/api/auth/login
Content-Type: application/json
{ "username": "vq-owner", "password": "VqOwnerPwd1!" }

HTTP 200
[Captures]
owner_jwt: jsonpath "$.access_token"


POST {{base_url}}/api/folders
Authorization: Bearer {{owner_jwt}}
Content-Type: application/json
{ "name": "vq" }

HTTP 201
[Captures]
folder_id: jsonpath "$.id"


POST {{base_url}}/api/files/upload
Authorization: Bearer {{owner_jwt}}
[MultipartFormData]
folder_id: {{folder_id}}
file: file,fixtures/version-quota-a.txt; text/plain

HTTP 201
[Captures]
file_id: jsonpath "$.id"


# The upload's own envelope delta is applied off the request path.
GET {{base_url}}/api/auth/me
Authorization: Bearer {{owner_jwt}}
[Options]
retry: 10
retry-interval: 200ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 400


PUT {{base_url}}/api/admin/versioning/snapshot-rules
Authorization: Bearer {{admin_jwt}}
Content-Type: application/json
{
  "folder_id": "{{folder_id}}",
  "snap_on_every_write": true,
  "enabled": true
}

HTTP 200
[Captures]
rule_id: jsonpath "$.id"


# ═════════════════════════════════════════════════════════════
# 1. A capture that fits is allowed, and is billed to the user NOW
# ═════════════════════════════════════════════════════════════
# The allowed half of the gate: without it, a check that refused every
# overwrite under capture would pass section 2.
PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{owner_jwt}}
[MultipartFormData]
file: file,fixtures/version-quota-b.txt; text/plain

HTTP 200


# Gap B: the version's 400 bytes are in the envelope without a sweep.
# Before the fix this stayed at 400 until `usage_reconcile` ran.
GET {{base_url}}/api/auth/me
Authorization: Bearer {{owner_jwt}}
[Options]
retry: 10
retry-interval: 200ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 800


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{owner_jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1
jsonpath "$.items[0].size" == 400


# ═════════════════════════════════════════════════════════════
# 2. A capture that does not fit is refused before the write
# ═════════════════════════════════════════════════════════════
# Gap A: growth is 0 (400 over 400), but a capture keeps the old 400
# billed, so 800 + 400 > 1000. Before the fix: 200, and the user ended
# at 1200 of 1000.
PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{owner_jwt}}
[MultipartFormData]
file: file,fixtures/version-quota-c.txt; text/plain

HTTP 507
[Asserts]
jsonpath "$.error_type" == "QuotaExceeded"


# The refused write changed nothing: same content, same history, same bill.
GET {{base_url}}/api/files/{{file_id}}
Authorization: Bearer {{owner_jwt}}

HTTP 200
[Asserts]
body contains "version quota fixture b."


GET {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{owner_jwt}}

HTTP 200
[Asserts]
jsonpath "$.items" count == 1


GET {{base_url}}/api/auth/me
Authorization: Bearer {{owner_jwt}}

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 800


# ═════════════════════════════════════════════════════════════
# 3. Dropping history frees the envelope at once, and the write fits
# ═════════════════════════════════════════════════════════════
DELETE {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{owner_jwt}}

HTTP 200
[Asserts]
jsonpath "$.deleted" == 1


GET {{base_url}}/api/auth/me
Authorization: Bearer {{owner_jwt}}

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 400


PUT {{base_url}}/api/files/{{file_id}}/content
Authorization: Bearer {{owner_jwt}}
[MultipartFormData]
file: file,fixtures/version-quota-c.txt; text/plain

HTTP 200


GET {{base_url}}/api/auth/me
Authorization: Bearer {{owner_jwt}}
[Options]
retry: 10
retry-interval: 200ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 800


# The sweep agrees with the live counters: both definitions of "billed"
# (triggers + deltas, and `storage.drive_billed_bytes`) give one number.
POST {{base_url}}/api/admin/jobs/usage_reconcile/trigger
Authorization: Bearer {{admin_jwt}}

HTTP 200


GET {{base_url}}/api/auth/me
Authorization: Bearer {{owner_jwt}}
[Options]
retry: 10
retry-interval: 200ms

HTTP 200
[Asserts]
jsonpath "$.full.storage_used_bytes" == 800


# ─────────────────────────────────────────────────────────────
# Teardown
# ─────────────────────────────────────────────────────────────
DELETE {{base_url}}/api/files/{{file_id}}/versions
Authorization: Bearer {{owner_jwt}}

HTTP 200


DELETE {{base_url}}/api/admin/versioning/snapshot-rules/{{rule_id}}
Authorization: Bearer {{admin_jwt}}

HTTP 204


DELETE {{base_url}}/api/admin/users/{{owner_id}}
Authorization: Bearer {{admin_jwt}}

HTTP 200

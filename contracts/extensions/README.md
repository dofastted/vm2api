# Extension contracts

Add `<name>.json` with `{"schema":1,"routes":[...]}` using the rows from
`contracts/routes.json`. Copy it byte for byte to `crates/gateway/gateway-bin/assets/extensions/`
under the same name. A row needs `method`, `path`, `aliases`, `group` and `status`; other fields are ignored.
The gateway appends these files in filename order before
compiling patterns and resolving owners. Each method and path (including aliases)
must be unique after normalizing parameter names. `:id` and `{model}` both match
one segment. A suffix like `{model}:generateContent` remains significant.
Paths and aliases must omit `.` and `..` segments. Choose a control-plane group
from `panel`, `oauth`, `vm_cluster`, `gemini_host`, `billing_shop`, or `integration`.
Run `node tools/ci/check-contracts.mjs` to validate routes and their copies.

Add `<name>.surfaces.json` with `{"schema":1,"surfaces":[...]}` for
`node tools/ci/check-surfaces.mjs`. Surface declarations live only here.

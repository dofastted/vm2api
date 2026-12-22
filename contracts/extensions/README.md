# Extension contracts

Add `<name>.json` with `{"schema":1,"routes":[...]}` using the rows from
`contracts/routes.json`. Copy it byte for byte to `crates/gateway/gateway-bin/assets/extensions/`
under the same name. The gateway appends these files in filename order before
compiling patterns and resolving owners. Each method and path (including aliases)
must be unique. Run `node scripts/ci/check-contracts.mjs` to check the copies.

Add `<name>.surfaces.json` with `{"schema":1,"surfaces":[...]}` for
`node scripts/ci/check-surfaces.mjs`. Surface declarations live only here.

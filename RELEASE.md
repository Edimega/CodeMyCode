# CodeMyCode Release Checklist

## Local Validation

Run the full non-signing gate:

```bash
npm run release:check
```

This validates icons, frontend build, Rust tests, Tauri config, bundled agent resources, and a real Tauri desktop build without generating installers.

Run the desktop smoke test:

```bash
npm run e2e:tauri
```

This builds the real Tauri app, launches the desktop binary, and verifies that it stays alive long enough to pass a boot smoke test.

## Signed Release

Set platform signing credentials in the environment, then run:

```bash
npm run release:signed
```

The script fails if signing is required but no signing identity or updater key material is configured.

Supported signing signals:

- `APPLE_SIGNING_IDENTITY`
- `APPLE_CERTIFICATE`
- `TAURI_SIGNING_PRIVATE_KEY`

Use `npm run tauri -- build -- --bundles app,dmg --ci` directly when you need custom Tauri bundle arguments after the validation gate passes.

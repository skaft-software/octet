# Pi 1.12.0 helper sources

`UPSTREAM.json` records the reference commit and the sha256 of every reviewed
dist file the shims bind or classify for Pi 1.12.0; `../manifests/1.12.0.json` is
the capability manifest that names them. Its `delta` covers every release since
1.6.0. Routes and classifications are unchanged from 1.6.0, so the releases in
between share that manifest (`alsoReviewed`).

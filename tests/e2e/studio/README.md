# Studio browser e2e

The Studio Next check signs in through Chrome against a local server with a
temporary database. It checks system appearance, saved overrides, native date
controls, and the script content security policy. The local pre-push script
runs it when Chrome and Playwright are available.

    cd tests/e2e/studio && npm ci
    cd ../../..
    cargo build -p aikoql
    node tests/e2e/studio/run-next.js

Set `AIKOQL_BIN` to use a different local server binary or `CHROME_BIN` to select
Chrome. Exit codes are 0 for pass, 1 for failure, and 77 for a missing dependency.

`run.js` remains available for running the Classic Studio suite against a binary
that serves Classic Studio.

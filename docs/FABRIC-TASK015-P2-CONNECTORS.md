# FABRIC-TASK015 — P2 Connectors Suite & Live Testing Enablement Guide

New workspace crate: `crates/providers/p2-connectors` (`aikoql-p2-connectors`).
All 8 P2 connector families are implemented with strict read-only safety invariants:
- Credentials come only from environment variable references (never embedded in URLs, logs, or errors) and are scrubbed via `scrub_secret`.
- HTTP responses are capped at `MAX_BODY` (8 MiB) before JSON parsing.
- SQL identifiers are validated fail-closed with `is_safe_ident`.
- Shared incremental / watermark / CDC cursor contract lives in `src/cdc.rs`.

## Connector Status Matrix

| Connector | Module | Wire / API | Live Driver Bundled | In-Process Tests |
|---|---|---|---|---|
| **HTTP / Socrata / REST** | `src/http_rest.rs` | HTTP/HTTPS JSON (`ureq`) | Yes | Loopback HTTP test |
| **MySQL / MariaDB** | `src/mysql.rs` | MySQL wire protocol (`mysql 28`) | Yes | SQL builder & safety test |
| **Snowflake** | `src/snowflake.rs` | Snowflake SQL REST API v2 (`/api/v2/statements`) | Yes | Loopback REST test |
| **BigQuery** | `src/bigquery.rs` | Google BigQuery REST API v2 | Yes | Loopback REST test |
| **Databricks** | `src/databricks.rs` | Databricks SQL Statement Execution API 2.0 | Yes | Loopback REST test |
| **Iceberg / S3 / Parquet** | `src/iceberg_s3.rs` | Apache Iceberg REST Catalog v1 | Yes | Loopback REST test |
| **SQL Server** | `src/sqlserver.rs` | TDS contract + discovery SQL | No (`DriverUnavailable`) | SQL builder & config test |
| **Oracle** | `src/oracle.rs` | OCI/ODPI-C contract + discovery SQL | No (`DriverUnavailable`) | SQL builder & config test |

## Live Docker Verification Results (19 Dec 2026)

Run via `cargo test -p aikoql-p2-connectors --test live_docker -- --ignored --nocapture --skip nyc_socrata`:
- **`mysql:8.4`** (`127.0.0.1:53306`): **PASS** — `live_mysql OK: tables=1, rows=2` (discovered `agencies` table with PK `agency_id`, read 2 rows).
- **`tabulario/iceberg-rest:latest`** (`127.0.0.1:58181`, Iceberg v2 table): **PASS** — `live_iceberg_rest OK: tables=["tax_lots"], cols=3`.
- **`http_rest`** (against live Iceberg REST `/v1/config`): **PASS** — `live_http_rest (Docker) OK: cols=2`. (Live external `data.cityofnewyork.us` returned Tyler Tech/Socrata HTTP 503 maintenance page during this run, confirming honest HTTP status error reporting.)
- **Not runnable in local Docker without extra drivers/cloud accounts:** `sqlserver` (requires `tiberius` TDS driver), `oracle` (requires Instant Client/ODPI-C + `oracle` crate), `snowflake`, `bigquery`, and `databricks` (require cloud accounts & tokens). All 5 are covered by in-process loopback HTTP/SQL tests (`p2_connectors.rs`: **6/6 passed**).

## What You Need To Do To Enable Live Testing

### 1. HTTP / Socrata / REST (easiest — works today)
- **No container required.** Optionally get a free Socrata App Token from NYC Open Data.
- Set env var (optional): `SOCRATA_APP_TOKEN=<token>`.
- Test against `https://data.cityofnewyork.us/resource/erm2-nwe9.json` with `socrata_params: true`, `auth_header: "X-App-Token"`.

### 2. MySQL / MariaDB (local Docker)
```powershell
docker run --name aikoql-mysql -e MYSQL_ROOT_PASSWORD=testpass -e MYSQL_DATABASE=nyc_demo -p 3306:3306 -d mysql:8.4
```
- Create a read-only user (`SELECT` + `SHOW VIEW` on `nyc_demo.*`).
- Set `MYSQL_HOST=127.0.0.1`, `MYSQL_PORT=3306`, `MYSQL_DATABASE=nyc_demo`, `MYSQL_USER=reader`, `MYSQL_PASSWORD=<pw>`.

### 3. Apache Iceberg REST Catalog + S3 / MinIO (local Docker)
```powershell
docker run --name aikoql-iceberg -p 8181:8181 -d tabulario/iceberg-rest
```
- Or use **Apache Polaris** / **Project Nessie** pointing at local MinIO (`S3_ENDPOINT=http://127.0.0.1:9000`).
- Set `ICEBERG_CATALOG_URL=http://127.0.0.1:8181`, `ICEBERG_NAMESPACE=nyc`, and optional `ICEBERG_TOKEN=<jwt>`.

### 4. SQL Server (local Docker + enable TDS driver)
```powershell
docker run --name aikoql-mssql -e "ACCEPT_EULA=Y" -e "MSSQL_SA_PASSWORD=YourStrong!Passw0rd" -p 1433:1433 -d mcr.microsoft.com/mssql/server:2022-latest
```
- To enable live wire execution in `sqlserver.rs`, add optional feature `tiberius` + `tokio` to `crates/providers/p2-connectors/Cargo.toml` and connect using `SqlServerConfig`.
- Set `SQLSERVER_HOST`, `SQLSERVER_DATABASE`, `SQLSERVER_SCHEMA`, `SQLSERVER_USER`, `SQLSERVER_PASSWORD`.

### 5. Oracle (local Docker + Instant Client / ODPI-C)
```powershell
docker run --name aikoql-oracle -e ORACLE_PASSWORD=YourStrongPass1 -p 1521:1521 -d gvenzl/oracle-free:23-slim
```
- Install **Oracle Instant Client Basic** (needed by ODPI-C / `oracle` crate).
- Add optional feature `oracle` to `crates/providers/p2-connectors/Cargo.toml`.
- Set `ORACLE_HOST`, `ORACLE_SERVICE_NAME=FREEPDB1`, `ORACLE_OWNER`, `ORACLE_USER`, `ORACLE_PASSWORD`.

### 6. Snowflake (cloud account required)
- Create a free trial Snowflake account + small warehouse (`WH_XS`) + read-only role.
- Generate a programmatic access token (PAT) or key-pair JWT.
- Set `SNOWFLAKE_ACCOUNT_URL=https://<org>-<acct>.snowflakecomputing.com`, `SNOWFLAKE_DATABASE`, `SNOWFLAKE_SCHEMA`, `SNOWFLAKE_WAREHOUSE`, `SNOWFLAKE_TOKEN`.

### 7. Google BigQuery (cloud account required)
- Create a GCP project with BigQuery API enabled + a service account with `roles/bigquery.dataViewer` and `roles/bigquery.jobUser`.
- Mint an OAuth2 bearer token (`gcloud auth print-access-token` or workload identity).
- Set `BIGQUERY_PROJECT_ID`, `BIGQUERY_DATASET_ID`, `BIGQUERY_TOKEN`.

### 8. Databricks (cloud account required)
- Provision a Databricks workspace + SQL Warehouse (`warehouse_id`) + Unity Catalog read-only grant (`USE CATALOG`, `USE SCHEMA`, `SELECT`).
- Create a Personal Access Token (PAT) or OAuth token.
- Set `DATABRICKS_HOST_URL=https://<workspace>.cloud.databricks.com`, `DATABRICKS_WAREHOUSE_ID`, `DATABRICKS_CATALOG`, `DATABRICKS_SCHEMA`, `DATABRICKS_TOKEN`.

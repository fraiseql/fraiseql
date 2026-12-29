# FraiseQL Deployment Security Guide

**Applies to**: FraiseQL 2.15.0
**Last updated**: 2026-08-30

> This guide described a **Python** deployment until 2026-08-30: a `python:3.13-slim`
> base, a `deploy/docker/Dockerfile.hardened` that is not in the repository, and a
> `fraiseql-server:local` image that was never published anywhere (a bare name resolves
> to `docker.io/library/fraiseql`, the Docker Hub official-images namespace, which this
> project cannot publish to). FraiseQL v2 is Rust. The sections below that name an
> artifact now name one that exists; the ones that describe posture rather than artifacts
> — network policy, secrets, compliance mappings, audit-log integrity — were already
> product-agnostic and are unchanged (#1220).

## Table of Contents

1. [Overview](#overview)
2. [Quick Start](#quick-start)
3. [Security Architecture](#security-architecture)
4. [Deployment Options](#deployment-options)
5. [Configuration](#configuration)
6. [Monitoring & Alerting](#monitoring--alerting)
7. [Compliance](#compliance)
8. [Troubleshooting](#troubleshooting)

---

## Overview

### What is actually shipped

**Runtime image**: `debian:bookworm-slim`, carrying one statically-configured Rust binary.
The builder stage is `rust:1.100.0-slim`; nothing from it reaches the runtime image. The
builder installs `curl`, `ca-certificates` and `g++` — build-only prerequisites for the
`v8` crate, which downloads a prebuilt static archive — and the runtime stage copies only
the binary, so none of them ships.

**Published as** (`.github/workflows/docker-build.yml`, on `v*` tags):

- `ghcr.io/fraiseql/server` — the default feature set
- `ghcr.io/fraiseql/server-full` — plus `rest-transport` and `arrow`
- `ghcr.io/fraiseql/server-platform` — the above plus every platform feature: `rest`,
  `arrow`, `functions-runtime-deno`, `sources`, `mcp`, `inbound`, `inbound-email`,
  `metrics`, `observers`, `federation`. This is the only tag that can serve a compiled
  schema declaring `functions` or `sources`: since #1326 a build refuses a section it
  cannot run rather than dropping it silently, so such a schema will not boot on the
  other two. It is **192 MiB** against `server-full`'s 117 MiB (measured 2026-09-13,
  uncompressed) — the Deno/V8 isolate plus the rest of the platform feature set.
- `fraiseql/server` on Docker Hub

**Compliance**: NIST 800-53, NIS2, ISO 27001, FedRAMP Moderate — see [Compliance](#compliance).

### Why `debian:bookworm-slim` and not distroless

The binary's only dynamic dependencies are `libc`, `libm` and `libgcc_s`, so distroless
is reachable. `bookworm-slim` is what ships today because it keeps a shell for incident
response and because nothing in the image links a system library that would make the
difference material — the PostgreSQL driver is the pure-Rust `tokio-postgres` + rustls
stack, and `libpq` appears nowhere in `Cargo.lock`. The runtime image installs **no**
packages beyond the base (#1133).

---

## Quick Start

### Build the image

There is one Dockerfile, at the repository root. It is the file the release workflow
builds and the one `tools/compose-stack-test.sh` exercises on the `Dagger — image` leg.

```bash
# Build the runtime image from the current tree
docker build --tag fraiseql-server:local .

# Scan it
docker run --rm -v /var/run/docker.sock:/var/run/docker.sock \
  aquasec/trivy:latest image \
  --severity HIGH,CRITICAL \
  fraiseql-server:local
```

Or pull a published one instead of building:

```bash
docker pull ghcr.io/fraiseql/server:2.15.0
```

### Deploy to Kubernetes

```bash
# Apply all security configurations
helm template fraiseql deploy/kubernetes/helm/fraiseql | kubectl apply -f -

# Verify deployment
kubectl get pods -n fraiseql-production
kubectl describe pod -n fraiseql-production -l app=fraiseql

# Check security context
kubectl get pod -n fraiseql-production -l app=fraiseql -o jsonpath='{.items[0].spec.securityContext}' | jq
```

---

## Security Architecture

### Defense-in-Depth Layers

```
┌─────────────────────────────────────────────────────────────┐
│                     Network Layer                            │
│  • Ingress TLS termination                                   │
│  • Network policies (zero-trust)                             │
│  • Rate limiting, DDoS protection                            │
└──────────────────────┬──────────────────────────────────────┘
                       │
┌──────────────────────▼──────────────────────────────────────┐
│                  Application Layer                           │
│  • Input validation                                          │
│  • CSRF protection                                           │
│  • GraphQL query complexity limits                           │
└──────────────────────┬──────────────────────────────────────┘
                       │
┌──────────────────────▼──────────────────────────────────────┐
│                   Container Layer                            │
│  • debian:bookworm-slim, one Rust binary, no added packages   │
│  • Non-root user (UID 65532)                                 │
│  • Read-only root filesystem                                 │
│  • No shell, minimal packages                                │
│  • Drop all capabilities                                     │
│  • Seccomp: RuntimeDefault                                   │
└──────────────────────┬──────────────────────────────────────┘
                       │
┌──────────────────────▼──────────────────────────────────────┐
│                Infrastructure Layer                          │
│  • Encrypted storage (at rest)                               │
│  • mTLS service mesh                                         │
│  • Secrets management (Vault/KMS)                            │
│  • Audit logging                                             │
└─────────────────────────────────────────────────────────────┘
```

### Security Features

#### Container Hardening

- ✅ Non-root user (UID 65532)
- ✅ Read-only root filesystem
- ✅ Dropped all Linux capabilities
- ✅ No privilege escalation
- ✅ Seccomp profile: RuntimeDefault
- ✅ AppArmor/SELinux compatible

#### Network Security

- ✅ Network policies (zero-trust)
- ✅ Ingress TLS with strong ciphers
- ✅ mTLS for service-to-service (recommended)
- ✅ Rate limiting and connection limits
- ✅ Egress filtering

#### Runtime Security

- ✅ Falco for threat detection
- ✅ Unauthorized process detection
- ✅ File integrity monitoring
- ✅ Network anomaly detection
- ✅ Automated alerting

---

## Deployment Options

### Option 1: Kubernetes (Recommended)

**Best for**: Production, government agencies, high-security environments

```bash
# Deploy with full security stack
helm template fraiseql deploy/kubernetes/helm/fraiseql | kubectl apply -f -

# Install Falco for runtime security
helm repo add falcosecurity https://falcosecurity.github.io/charts
helm install falco falcosecurity/falco \
  --namespace falco --create-namespace \
  --set-file customRules.fraiseql=deploy/security/falco-rules.yaml
```

**Security features**:

- Pod Security Standards: restricted
- Network policies (zero-trust)
- Read-only root filesystem
- Resource limits
- Horizontal Pod Autoscaler
- Pod Disruption Budget
- Secrets management

### Option 2: Docker Compose

**Best for**: Development, staging, small deployments

Use the repository's root `docker-compose.yml`. It is the **one** Compose stack this
project verifies: `tools/compose-stack-test.sh` brings it up on the image the current
branch builds, waits for the container's own HEALTHCHECK, queries it through the
published port, and then inserts a row behind the engine's back and requires that row in
the answer. It runs as a step on the `Dagger — image` leg.

```bash
docker compose up -d
docker compose ps          # the server must reach `healthy`, not just `running`
```

There is deliberately no second, inline copy of the stack here. This section used to
carry one, pinning `fraiseql-server:local` — an image that has never existed — and
setting `DATABASE_URL` and nothing else, so a container started from it exited on
`cors_enabled is true but cors_origins is empty in production mode` before it ever
reached the missing schema. Five other operator-facing stacks were deleted for the same
class of defect on 2026-08-28; see the header comment of `docker-compose.yml` for what
each of them was doing wrong.

For the hardening that snippet was trying to show — read-only root filesystem, dropped
capabilities, `no-new-privileges`, non-root UID, seccomp — see the Helm chart's
`templates/deployment.yaml`, which `tools/chart-deploy-test.sh` renders, deploys and
queries on every run of the image leg.

It used to point at `deploy/kubernetes/fraiseql-hardened.yaml` and say that file was
"rendered and checked by `tools/chart-deploy-test.sh`". That was not true —
`chart-deploy-test.sh` only ever touched `deploy/kubernetes/helm/fraiseql` — and the
file has since been deleted as an ungated duplicate (#1218).

### Option 3: Cloud Services

#### AWS ECS/Fargate

```json
{
  "family": "fraiseql",
  "containerDefinitions": [
    {
      "name": "fraiseql",
      "image": "ghcr.io/fraiseql/server:2.15.0",
      "user": "65532",
      "readonlyRootFilesystem": true,
      "linuxParameters": {
        "capabilities": {
          "drop": ["ALL"]
        }
      },
      "secrets": [
        {
          "name": "DATABASE_URL",
          "valueFrom": "arn:aws:secretsmanager:region:account:secret:fraiseql-db-url"
        }
      ]
    }
  ]
}
```

#### Google Cloud Run

```bash
gcloud run deploy fraiseql \
  --image=ghcr.io/fraiseql/server:2.15.0 \
  --platform=managed \
  --region=us-central1 \
  --no-allow-unauthenticated \
  --service-account=fraiseql@your-project.iam.gserviceaccount.com \
  --set-secrets=DATABASE_URL=fraiseql-db-url:latest \
  --execution-environment=gen2 \
  --no-cpu-throttling \
  --min-instances=1 \
  --max-instances=10
```

---

## Configuration

### Environment Variables

```bash
# Required
DATABASE_URL=postgresql://user:pass@host:5432/db

# Optional
FRAISEQL_PRODUCTION=true
LOG_LEVEL=INFO
WORKERS=4
MAX_CONNECTIONS=100

# Observability
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4318
PROMETHEUS_MULTIPROC_DIR=/tmp/prometheus
```

### Secrets Management

**DO NOT** hardcode secrets in configuration files.

#### Option 1: Kubernetes Secrets + External Secrets Operator

```yaml
apiVersion: external-secrets.io/v1beta1
kind: ExternalSecret
metadata:
  name: fraiseql-secrets
  namespace: fraiseql-production
spec:
  secretStoreRef:
    name: vault-backend
    kind: SecretStore
  target:
    name: fraiseql-secrets
  data:
  - secretKey: DATABASE_URL
    remoteRef:
      key: fraiseql/production
      property: database_url
```

#### Option 2: AWS Secrets Manager

```bash
# Store secret
aws secretsmanager create-secret \
  --name fraiseql/database-url \
  --secret-string "postgresql://user:pass@host:5432/db"

# Reference in ECS task definition
"secrets": [
  {
    "name": "DATABASE_URL",
    "valueFrom": "arn:aws:secretsmanager:region:account:secret:fraiseql/database-url"
  }
]
```

#### Option 3: HashiCorp Vault

```bash
# Write secret
vault kv put secret/fraiseql/production \
  database_url="postgresql://user:pass@host:5432/db"

# Inject via Vault Agent
vault agent -config=vault-agent-config.hcl
```

---

## Monitoring & Alerting

### Metrics (Prometheus)

```yaml
# Prometheus scrape config
scrape_configs:
  - job_name: 'fraiseql'
    kubernetes_sd_configs:
      - role: pod
        namespaces:
          names:
            - fraiseql-production
    relabel_configs:
      - source_labels: [__meta_kubernetes_pod_annotation_prometheus_io_scrape]
        action: keep
        regex: true
      - source_labels: [__meta_kubernetes_pod_annotation_prometheus_io_path]
        action: replace
        target_label: __metrics_path__
        regex: (.+)
```

**Key Metrics**:

- `fraiseql_requests_total` - Total HTTP requests
- `fraiseql_request_duration_seconds` - Request latency
- `fraiseql_graphql_queries_total` - GraphQL queries
- `fraiseql_database_connections` - Active DB connections
- `fraiseql_errors_total` - Application errors

### Logs (Structured JSON)

```python
# Application logging configuration
{
  "timestamp": "2025-12-09T15:45:00Z",
  "level": "INFO",
  "logger": "fraiseql.api",
  "message": "GraphQL query executed",
  "query": "{ users { id name } }",
  "duration_ms": 42,
  "user_id": "user-123",
  "trace_id": "abc123def456"
}
```

### Security Alerts (Falco)

Falco rules monitor for:

- ✅ Unexpected processes
- ✅ Shell execution
- ✅ Unauthorized file writes
- ✅ Privilege escalation attempts
- ✅ Crypto mining activity
- ✅ Package manager execution
- ✅ Sensitive file access

**Alert Destinations**:

- Slack
- PagerDuty
- Email
- Prometheus metrics
- SIEM (Splunk, ELK)

### Health Checks

```bash
# Liveness — is the PROCESS alive? Always 200, no dependency call (#1217)
curl -f http://localhost:8000/live

# Readiness — ready for traffic? 503 while the database is unreachable
curl -f http://localhost:8000/readiness

# Startup — before a pod has served, an unreachable database IS a startup failure
curl -f http://localhost:8000/health

# Operator status — the full subsystem report; 200 healthy or degraded, 503 when the
# database is down. Do NOT probe liveness with this: it restarts every pod through a
# database outage, which restarting cannot fix.
curl -s http://localhost:8000/health | jq
```

The path was `/ready` in this guide until 2026-08-30. There is no `/ready` endpoint;
`curl -f` against it answers 404, and a probe configured from this line would have failed
every check.

---

## Compliance

### NIST 800-53 Controls

| Control | Requirement | Implementation |
|---------|-------------|----------------|
| **SI-2** | Flaw Remediation | Weekly Trivy scans, 7-day patch SLA |
| **SI-3** | Malicious Code Protection | Falco runtime monitoring |
| **SI-4** | System Monitoring | Prometheus, Falco, structured logs |
| **AC-2** | Account Management | Non-root user, no password auth |
| **SC-7** | Boundary Protection | Network policies, ingress TLS |

### NIS2 Directive (EU)

| Article | Requirement | Implementation |
|---------|-------------|----------------|
| **Article 21** | Risk Management | Documented risk assessment, .trivyignore |
| **Article 23** | Incident Reporting | Automated alerts, 24h/72h/1-month capability |
| **Article 24** | Vulnerability Database | Weekly CVE monitoring, GitHub issues |

### ISO 27001:2022

| Control | Requirement | Implementation |
|---------|-------------|----------------|
| **A.8.1** | User Endpoint Devices | Hardened containers, minimal attack surface |
| **A.8.9** | Configuration Management | Immutable infrastructure, GitOps |
| **A.8.12** | Data Leakage Prevention | Read-only filesystem, network policies |

### FedRAMP Moderate

- ✅ Continuous monitoring (weekly Trivy scans)
- ✅ SBOM generation (syft)
- ✅ Vulnerability tracking (GitHub issues)
- ✅ Incident response (24-hour SLA for CRITICAL)
- ✅ Encryption at rest and in transit

### Evidence Collection

```bash
# Generate compliance report
trivy image fraiseql-server:local \
  --format template \
  --template "@contrib/html.tpl" \
  --output fraiseql-compliance-report.html

# Generate SBOM for audit
syft fraiseql-server:local \
  -o spdx-json \
  --file fraiseql-sbom.spdx.json

# Export security policies
kubectl get networkpolicies,podsecuritypolicies,securitycontextconstraints \
  -n fraiseql-production \
  -o yaml > security-policies-export.yaml
```

---

## Troubleshooting

### Issue 1: Container Won't Start (Read-Only Filesystem)

**Symptoms**: Container crashes with "Read-only file system" error

**Solution**: Ensure `/tmp` and cache directories are writable:

```yaml
# Kubernetes
volumeMounts:
- name: tmp
  mountPath: /tmp
- name: cache
  mountPath: /var/cache

volumes:
- name: tmp
  emptyDir: {}
- name: cache
  emptyDir: {}
```

```bash
# Docker
docker run --read-only \
  --tmpfs /tmp:rw,noexec,nosuid,size=100m \
  --tmpfs /var/cache:rw,noexec,nosuid,size=50m \
  fraiseql-server:local
```

### Issue 2: Permission Denied Errors

**Symptoms**: "Permission denied" when accessing files/directories

**Solution**: Check user ownership and permissions:

```bash
# Debug: Run with shell access (development only)
docker run --rm -it \
  --entrypoint /bin/bash \
  fraiseql-server:local

# Check user ID
id
# Expected: uid=65532(fraiseql) gid=65532(fraiseql)

# Check file ownership
ls -la /app
# Expected: fraiseql:fraiseql ownership
```

### Issue 3: Network Policy Blocking Connections

**Symptoms**: Database connection timeouts, DNS resolution failures

**Solution**: Verify network policies allow required traffic:

```bash
# List network policies
kubectl get networkpolicies -n fraiseql-production

# Test database connectivity
kubectl run -n fraiseql-production test-pod \
  --image=postgres:18-alpine \
  --rm -it --restart=Never \
  -- psql "postgresql://user:pass@postgres:5432/db"

# Check DNS resolution
kubectl run -n fraiseql-production test-pod \
  --image=busybox \
  --rm -it --restart=Never \
  -- nslookup postgres
```

### Issue 4: High/Critical Vulnerabilities Detected

**Symptoms**: Trivy scan shows new HIGH/CRITICAL vulnerabilities

**Response Plan**:

1. **Assess Impact** (< 4 hours)

   ```bash
   # Get vulnerability details
   trivy image fraiseql-server:local \
     --severity HIGH,CRITICAL \
     --format json | jq
   ```

2. **Check Exploitability**
   - Review CVE details in NVD
   - Assess if vulnerability is exploitable in FraiseQL context
   - Document findings

3. **Apply Patch** (< 7 days for HIGH, < 24 hours for CRITICAL)

   ```bash
   # Pull the latest base images (builder and runtime)
   docker pull rust:1.100.0-slim
   docker pull debian:bookworm-slim

   # Rebuild
   docker build -t fraiseql-server:local .

   # Re-scan
   trivy image fraiseql-server:local --severity HIGH,CRITICAL
   ```

4. **Deploy Update**

   ```bash
   # Canary deployment
   kubectl set image deployment/fraiseql \
     fraiseql=ghcr.io/fraiseql/server:2.15.0 \
     -n fraiseql-production

   # Monitor rollout
   kubectl rollout status deployment/fraiseql -n fraiseql-production
   ```

5. **Verify Fix**

   ```bash
   # Final scan
   trivy image fraiseql-server:local

   # Update .trivyignore if needed
   # Remove fixed CVEs
   ```

---

## Rate Limiter Degradation Mode

When Redis is unavailable, the rate limiter operates in **fail-open** mode:
all requests are allowed through, and a cumulative error counter is incremented.

**Why fail-open**: A fail-closed rate limiter would cause a total service outage
whenever Redis is unavailable, which is worse than temporarily allowing unthrottled
traffic. The trade-off is explicitly chosen.

**Monitoring**: Watch the `fraiseql_rate_limit_redis_errors_total` Prometheus metric.
Alert when this counter increases, indicating Redis connectivity issues.
The requests a limit refused, on every transport, are counted in
`fraiseql_rate_limit_rejected_total{scope="ip|user|path|admin"}`, by the budget that refused
them; a fail-open window shows as that counter going flat while traffic continues.

**Mitigation**: Deploy Redis with high availability (Sentinel or Cluster) to minimize
fail-open windows. Consider adding a local in-memory fallback rate limiter for
critical endpoints.

---

## Audit Log Integrity

FraiseQL does not chain its audit records: no record carries the hash of the one before
it, so nothing detects an edited or deleted record (tracked in #1630). What the
`fraiseql-server` binary records today, and where:

In the database:

- **Mutation change log**: one row in `core.tb_entity_change_log` per mutation that
  succeeds and changes state, written in the mutation's own transaction. It carries the
  entity type and id, the verb, the after-image, `tenant_id`, `trace_id`, `actor_type`
  and `acting_for` (see [Audit logging: the actor model](../docs/features/audit-logging.md)).
  On by default; `FRAISEQL_CHANGELOG_ENABLED=false`, `[changelog] write_enabled = false`
  or a mutation's own opt-out turns it off. Read it through `core.v_entity_change_log`.
- **RBAC changes**: one row in `fraiseql_control.fraiseql_permission_audit` per role,
  permission or assignment change made through the RBAC management API, in the same
  transaction as the change. The server creates the table at boot, as the control role,
  when an admin token is configured (see
  [the control database role](../docs/operations/control-database.md));
  `GET /api/audit/permissions` reads it.

In the log output only, as `tracing` records (`FRAISEQL_LOG_FORMAT=json` for JSON):

- **Security events**: sign-in outcomes of the first-party auth flows (local password,
  password reset and email verification, email OTP, TOTP MFA, SAML, anonymous sessions,
  account linking), session creation and revocation, authorization denials on GraphQL
  operations, and admin SQL executions. `INFO` `Security event: successful operation` or
  `WARN` `Security event: failed operation` (with `error`), carrying `event_type`,
  `secret_type`, `subject`, `operation` and `context`.
- **Mutations**: one `INFO` record per successful mutation, target
  `fraiseql::mutation_audit`, message `mutation.executed`, with `mutation_name`,
  `entity_type`, `operation` and `tenant_id`, while `audit_logging_enabled` is on (below).

In memory only, gone when the process restarts:

- **Tenant lifecycle events** of the multi-tenant admin API.

Whoever can write to the database can rewrite both tables, and whoever controls the
server's log output can drop records from it.

The library's `fraiseql_core::security::AuditLogger` writes to a table that no migration
creates (`fraiseql_audit_logs` does not exist unless you create it, #1630), and the binary
never constructs that logger: it is for an application that embeds the library and creates
the table itself.

**Recommendation for high-compliance environments** (SOC2, PCI-DSS): ship those
events off the host as they are written, to a store an attacker on the database or
the server cannot rewrite (S3 with Object Lock, CloudWatch Logs, or a SIEM such as
Splunk or Loki), and treat that store as the record.

### External Audit Log Export

Auditing is switched in `fraiseql.toml`, and is on unless written off:

```toml
[security.enterprise]
audit_logging_enabled = true
audit_refusals_per_window = 20
audit_refusal_window_seconds = 60
```

`audit_logging_enabled` records mutations and refused requests: a request refused for its
credential (`auth_failure`) or its tenant (`admission_refused`), and a principal denied
what it selected (`authorization_denied`), on every transport. Refused requests follow the
server's own schema for the whole process; a tenant's schema switches only that tenant's
mutation records, and the server warns once when a tenant's values differ.

One client's credential refusals and its tenant refusals are each recorded up to
`audit_refusals_per_window` in each window of `audit_refusal_window_seconds`: the two kinds
are counted separately, so one client writes up to twice that many. The rest are counted
on `fraiseql_audit_records_suppressed_total{event_type}`, and one record per client, kind
and window, at step `summary`, says how many (`N refusals suppressed`, with `peer_ip`,
`tenant`, `window_start` and `window_seconds` in its context). A summary's `secret_type`
and `subject` say nothing about the refusals it covers. A denial is always recorded.

- A client is its address as the rate limiter reads it (`X-Forwarded-For` only from a
  trusted proxy), an `IPv6` client by its /64. A tenant refusal counts per authenticated
  principal's tenant as well: one address's principals of two tenants each have their
  own count. The tenant a request names never earns a count. Work the server runs later
  for a stored caller counts per tenant it runs as.
- The count is per process: `R` replicas record up to `R` times as many. A sender with
  many addresses records that many per address; at most 10 000 clients are counted at
  once, and the one refused least recently is summarised to make room.
- A summary is written when its client's next window opens, at the next sweep (once a
  window), or on a graceful shutdown. A process that is killed loses the summaries it had
  not written.

`fraiseql-core` ships two export sinks, `SyslogAuditExporter` (the `audit-syslog`
feature) and `WebhookAuditExporter` (`audit-webhook`), which feed the library's
`AuditLogger` above, for an application that embeds the library. The `fraiseql-server`
binary has no configuration for them: with the binary, ship the log records above.

**Shipping the binary's log records to common external stores** (with
`FRAISEQL_LOG_FORMAT=json`, so a collector can select records by `event_type` or by
the `fraiseql::mutation_audit` target):

| Store | Method | Notes |
|-------|--------|-------|
| **S3 (immutable)** | Fluent Bit or Vector reading the container's stdout | Enable S3 Object Lock for WORM compliance |
| **Splunk** | Fluent Bit or Vector → Splunk HEC endpoint | `https://splunk:8088/services/collector/event` |
| **Grafana Loki** | Promtail, Grafana Alloy or Fluent Bit | Keep the JSON fields as labels or structured metadata |
| **CloudWatch Logs** | Fluent Bit sidecar with the CloudWatch output | |
| **Elasticsearch** | Fluent Bit or Vector → Elasticsearch bulk API | |

**Recommendation for SOC2/PCI compliance:** ship those records off the host as they are
written, to a store with write-once retention (S3 with Object Lock, or a SIEM). That
write-once copy is the one that survives a compromised database or server.

---

## OpenTelemetry Distributed Tracing

FraiseQL ships with OpenTelemetry support compiled in by default. OTLP export
activates only when an endpoint is configured — there is zero overhead otherwise.

### Configuration

Set the OTLP endpoint via environment variable or config file:

```bash
# Environment variable (takes effect without config file changes)
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4317

# Or in fraiseql.toml / ServerConfig
otlp_endpoint = "http://otel-collector:4317"
otlp_export_timeout_secs = 10
tracing_service_name = "fraiseql"
```

### Kubernetes with OpenTelemetry Collector

Deploy an OpenTelemetry Collector as a sidecar or DaemonSet, then point
FraiseQL at it:

```yaml
env:
  - name: OTEL_EXPORTER_OTLP_ENDPOINT
    value: "http://otel-collector:4317"
```

### Security Considerations

- OTLP traffic should stay within the cluster network (use ClusterIP services).
- If exporting to an external collector, use TLS (`https://`) endpoints.
- Trace data may contain query text and field names — ensure your collector
  and backend have appropriate access controls.

---

## Additional Resources

- **Security Remediation Plan**: `docs/security/vulnerability-remediation-plan.md`
- **Distroless Assessment**: `security-assessment-2025-12-09-distroless.md`
- **Weekly Security Alerts**: `.github/workflows/security-alerts.yml`
- **Trivy Exceptions**: `.trivyignore`
- **Falco Rules**: `deploy/security/falco-rules.yaml`

## Support

For security issues, contact: security@fraiseql.io
For general questions: docs@fraiseql.io

---

**Last Updated**: 2025-12-09
**Document Version**: 1.0
**Approved By**: Security Team

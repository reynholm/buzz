# Buzz webhook gateway

Install one gateway with a dedicated PostgreSQL database. Before installing, create these Kubernetes Secrets in the release namespace.

| Secret (default name) | Keys |
| --- | --- |
| `buzz-webhook-gateway` | `DATABASE_URL` for the runtime login and `BUZZ_WEBHOOK_SECRET_KEYRING`; add `BUZZ_WEBHOOK_SIGNING_KEY` unless a remote signer is configured |
| `buzz-webhook-gateway-migrations` | `DATABASE_URL` for the migration owner |

Create the runtime login first and set `migration.runtimeDatabaseRole` to its name. The pre-install and pre-upgrade Job runs the same image as the Deployment with `--migrate-only`. It applies the schema and grants the runtime login data access. The initial migration expects a fresh database. Both Secrets must exist before the hook runs. See the [gateway configuration](../../../crates/buzz-webhook-gateway/README.md) for the key formats and integration setup.

## Install

Build the image from this revision with `Dockerfile.webhook-gateway` and
run `scripts/smoke-webhook-gateway-image.sh <image>` against it. Publish the
tested image to your registry, then install the local chart. The Deployment
and migration Job use the same image. Prefer a digest for a deployed revision.

```sh
helm upgrade --install webhook ./deploy/charts/buzz-webhook-gateway \
  --namespace "$NAMESPACE" --set-string image.repository="$IMAGE_REPOSITORY" \
  --set-string image.digest="$IMAGE_DIGEST" \
  --set-string migration.runtimeDatabaseRole="$RUNTIME_ROLE" --wait
```

Use `extraEnv` for optional gateway settings and `serviceAccountName` to
select an existing workload identity. Once the owner API is reachable at its
public HTTPS origin, configure the relay's `BUZZ_WEBHOOK_GATEWAY_API` so
clients can discover it in NIP-11.

## Connect

The `<release>` ClusterIP Service serves webhook intake and configured owner management routes on port 8080. Preserve the Host header when routing HTTPS requests. Kubernetes probes `/_liveness` (startup and liveness) and `/_readiness` on the private container port 8081. Prometheus can scrape `GET /metrics` on that port. It is not exposed by the Service. To allow monitoring ingress, enable `networkPolicy.monitoring` and provide both `namespaceSelector` and `podSelector` match labels for the scraper.

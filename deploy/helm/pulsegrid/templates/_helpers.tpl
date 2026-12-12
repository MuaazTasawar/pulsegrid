{{/* Chart name, cut to the 63 characters Kubernetes allows. */}}
{{- define "pulsegrid.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* Release-qualified name. Leaves room for the -worker-<group> suffix. */}}
{{- define "pulsegrid.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 40 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 40 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 40 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "pulsegrid.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
app.kubernetes.io/name: {{ include "pulsegrid.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ include "pulsegrid.tag" . | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/* Selector labels; call with (dict "ctx" $ "component" "coordinator"). */}}
{{- define "pulsegrid.selectorLabels" -}}
app.kubernetes.io/name: {{ include "pulsegrid.name" .ctx }}
app.kubernetes.io/instance: {{ .ctx.Release.Name }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "pulsegrid.tag" -}}
{{- default .Chart.AppVersion .Values.image.tag -}}
{{- end -}}

{{- define "pulsegrid.image" -}}
{{- printf "%s:%s" .Values.image.repository (include "pulsegrid.tag" .) -}}
{{- end -}}

{{- define "pulsegrid.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "pulsegrid.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "pulsegrid.secretName" -}}
{{- default (printf "%s-secrets" (include "pulsegrid.fullname" .)) .Values.secrets.existingSecret -}}
{{- end -}}

{{- define "pulsegrid.coordinatorName" -}}
{{- printf "%s-coordinator" (include "pulsegrid.fullname" .) -}}
{{- end -}}

{{/* Call with (dict "ctx" $ "group" $group). */}}
{{- define "pulsegrid.workerName" -}}
{{- printf "%s-worker-%s" (include "pulsegrid.fullname" .ctx) .group.name -}}
{{- end -}}

{{/* The URL devices are told to open for a worker group. */}}
{{- define "pulsegrid.workerPublicUrl" -}}
{{- $ctx := .ctx -}}
{{- if .group.publicUrl -}}
{{- .group.publicUrl -}}
{{- else if $ctx.Values.ingress.enabled -}}
{{- printf "%s://%s.%s" (ternary "wss" "ws" $ctx.Values.ingress.tls) .group.name $ctx.Values.ingress.workerHostSuffix -}}
{{- else -}}
{{- printf "ws://%s:%v" (include "pulsegrid.workerName" .) $ctx.Values.workers.port -}}
{{- end -}}
{{- end -}}

{{- define "pulsegrid.poolName" -}}
{{- printf "%s-pool-%s" (include "pulsegrid.fullname" .ctx) .pool.name -}}
{{- end -}}

{{/*
The URL a pool's workers give out. `{hostname}` is replaced by each worker
with its pod name, so every pod has its own address.
*/}}
{{- define "pulsegrid.poolPublicUrl" -}}
{{- $ctx := .ctx -}}
{{- if .pool.publicUrl -}}
{{- .pool.publicUrl -}}
{{- else if $ctx.Values.ingress.enabled -}}
{{- printf "%s://{hostname}.%s" (ternary "wss" "ws" $ctx.Values.ingress.tls) $ctx.Values.ingress.workerHostSuffix -}}
{{- else -}}
{{- printf "ws://{hostname}.%s.%s.svc:%v" (include "pulsegrid.poolName" .) $ctx.Release.Namespace $ctx.Values.workers.port -}}
{{- end -}}
{{- end -}}

{{/* The most pods a pool can have. */}}
{{- define "pulsegrid.poolMaxReplicas" -}}
{{- if and .autoscaling .autoscaling.enabled -}}
{{- .autoscaling.maxReplicas -}}
{{- else -}}
{{- .replicas -}}
{{- end -}}
{{- end -}}

{{/* Connection URLs of the in-cluster dependencies (devDependencies). */}}
{{- define "pulsegrid.dev.databaseUrl" -}}
{{- printf "postgres://pulsegrid:%s@%s-postgres:5432/pulsegrid" .Values.devDependencies.postgres.password (include "pulsegrid.fullname" .) -}}
{{- end -}}
{{- define "pulsegrid.dev.redisUrl" -}}
{{- printf "redis://%s-redis:6379" (include "pulsegrid.fullname" .) -}}
{{- end -}}
{{- define "pulsegrid.dev.natsUrl" -}}
{{- printf "nats://%s-nats:4222" (include "pulsegrid.fullname" .) -}}
{{- end -}}

{{/* An env entry read from the release's Secret. */}}
{{- define "pulsegrid.secretEnv" -}}
- name: {{ .name }}
  valueFrom:
    secretKeyRef:
      name: {{ include "pulsegrid.secretName" .ctx }}
      key: {{ .key }}
{{- end -}}

{{/* Env entries from a map, sorted so the output is stable. */}}
{{- define "pulsegrid.extraEnv" -}}
{{- range $k, $v := . }}
- name: {{ $k }}
  value: {{ $v | quote }}
{{- end -}}
{{- end -}}

{{/*
Checks that cannot be expressed in the schema: worker groups must not share a
shard prefix or a name, and secrets must be given one way or another.
*/}}
{{- define "pulsegrid.validate" -}}
{{- $seen := dict -}}
{{- $names := dict -}}
{{- range .Values.workers.groups -}}
{{- if hasKey $names .name -}}
{{- fail (printf "workers.groups: the name %q is used twice" .name) -}}
{{- end -}}
{{- $_ := set $names .name true -}}
{{- $group := .name -}}
{{- range .shards -}}
{{- if hasKey $seen . -}}
{{- fail (printf "workers.groups: shard %q is in group %q and group %q; a shard is held by one worker" . (get $seen .) $group) -}}
{{- end -}}
{{- $_ := set $seen . $group -}}
{{- end -}}
{{- end -}}
{{- if not (or .Values.workers.groups .Values.workers.pools) -}}
{{- fail "workers: list at least one group or pool" -}}
{{- end -}}
{{- /* A pool entry of n characters stands for 32^(4-n) shards. */ -}}
{{- $sizes := dict "1" 32768 "2" 1024 "3" 32 "4" 1 -}}
{{- $pools := dict -}}
{{- $poolEntries := list -}}
{{- range .Values.workers.pools -}}
{{- if hasKey $pools .name -}}
{{- fail (printf "workers.pools: the name %q is used twice" .name) -}}
{{- end -}}
{{- $_ := set $pools .name true -}}
{{- $pool := . -}}
{{- $count := 0 -}}
{{- range .shards -}}
{{- $count = add $count (get $sizes (toString (len .))) -}}
{{- $entry := . -}}
{{- range $shard, $group := $seen -}}
{{- if hasPrefix $entry $shard -}}
{{- fail (printf "workers.pools: %q of pool %q covers shard %q of group %q; a shard is held by one worker" $entry $pool.name $shard $group) -}}
{{- end -}}
{{- end -}}
{{- range $poolEntries -}}
{{- if or (hasPrefix $entry .entry) (hasPrefix .entry $entry) -}}
{{- fail (printf "workers.pools: %q of pool %q overlaps %q of pool %q" $entry $pool.name .entry .pool) -}}
{{- end -}}
{{- end -}}
{{- $poolEntries = append $poolEntries (dict "entry" $entry "pool" $pool.name) -}}
{{- end -}}
{{- if gt (int $count) 1024 -}}
{{- fail (printf "workers.pools: pool %q has %d shards, more than 1024; use longer prefixes" .name (int $count)) -}}
{{- end -}}
{{- if and .autoscaling .autoscaling.enabled -}}
{{- if not .autoscaling.prometheusServerAddress -}}
{{- fail (printf "workers.pools: pool %q scales automatically, so autoscaling.prometheusServerAddress is required" .name) -}}
{{- end -}}
{{- if gt (int .autoscaling.minReplicas) (int .autoscaling.maxReplicas) -}}
{{- fail (printf "workers.pools: pool %q has autoscaling.minReplicas above maxReplicas" .name) -}}
{{- end -}}
{{- end -}}
{{- if and .publicUrl (not (contains "{hostname}" .publicUrl)) -}}
{{- fail (printf "workers.pools: the publicUrl of pool %q must contain {hostname}, so each worker has its own address" .name) -}}
{{- end -}}
{{- end -}}
{{- $sso := .Values.coordinator.sso -}}
{{- if $sso.enabled -}}
{{- range $field := list "issuerUrl" "clientId" "redirectUrl" "roleMap" -}}
{{- if not (get $sso $field) -}}
{{- fail (printf "coordinator.sso.%s is required when coordinator.sso.enabled is true" $field) -}}
{{- end -}}
{{- end -}}
{{- if not (hasSuffix "/dashboard/auth/callback" $sso.redirectUrl) -}}
{{- fail "coordinator.sso.redirectUrl must end with /dashboard/auth/callback" -}}
{{- end -}}
{{- if and (not $.Values.secrets.existingSecret) (not $.Values.secrets.oidcClientSecret) -}}
{{- fail "secrets.oidcClientSecret is required when coordinator.sso.enabled is true (or put oidc-client-secret in secrets.existingSecret)" -}}
{{- end -}}
{{- end -}}
{{- if not .Values.secrets.existingSecret -}}
{{- if not .Values.secrets.jwtSecret -}}
{{- fail "secrets.jwtSecret is required (or set secrets.existingSecret)" -}}
{{- end -}}
{{- if not .Values.devDependencies.enabled -}}
{{- if not (and .Values.secrets.databaseUrl .Values.secrets.redisUrl .Values.secrets.natsUrl) -}}
{{- fail "secrets.databaseUrl, secrets.redisUrl and secrets.natsUrl are required unless devDependencies.enabled is true (or set secrets.existingSecret)" -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* "true" when every worker group has an explicit public URL. */}}
{{- define "pulsegrid.hasPublicUrls" -}}
{{- $all := true -}}
{{- range .Values.workers.groups -}}
{{- if not .publicUrl -}}{{- $all = false -}}{{- end -}}
{{- end -}}
{{- range .Values.workers.pools -}}
{{- if not .publicUrl -}}{{- $all = false -}}{{- end -}}
{{- end -}}
{{- if $all -}}true{{- end -}}
{{- end -}}

{{/* Space-separated in-cluster URLs of every worker group. */}}
{{- define "pulsegrid.testWorkerUrls" -}}
{{- $urls := list -}}
{{- range .Values.workers.groups -}}
{{- $urls = append $urls (printf "http://%s:%v" (include "pulsegrid.workerName" (dict "ctx" $ "group" .)) $.Values.workers.port) -}}
{{- end -}}
{{- /* A pool's headless Service answers with one of its pods. */ -}}
{{- range .Values.workers.pools -}}
{{- $urls = append $urls (printf "http://%s:%v" (include "pulsegrid.poolName" (dict "ctx" $ "pool" .)) $.Values.workers.port) -}}
{{- end -}}
{{- join " " $urls -}}
{{- end -}}

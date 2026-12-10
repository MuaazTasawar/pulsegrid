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
{{- if $all -}}true{{- end -}}
{{- end -}}

{{/* Space-separated in-cluster URLs of every worker group. */}}
{{- define "pulsegrid.testWorkerUrls" -}}
{{- $urls := list -}}
{{- range .Values.workers.groups -}}
{{- $urls = append $urls (printf "http://%s:%v" (include "pulsegrid.workerName" (dict "ctx" $ "group" .)) $.Values.workers.port) -}}
{{- end -}}
{{- join " " $urls -}}
{{- end -}}

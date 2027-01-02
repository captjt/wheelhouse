{{- define "wheelhouse-yard.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "wheelhouse-yard.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "wheelhouse-yard.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "wheelhouse-yard.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "wheelhouse-yard.selectorLabels" -}}
app.kubernetes.io/name: {{ include "wheelhouse-yard.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{- define "wheelhouse-yard.leaseName" -}}
{{- .Values.connector.leaseName | default (printf "%s-leader" (include "wheelhouse-yard.fullname" .)) -}}
{{- end -}}

{{- define "wheelhouse-yard.effectiveEgressProfile" -}}
{{- $profile := .egressProfile | default "" -}}
{{- $hosts := .egressHosts | default list -}}
{{- if eq $profile "" -}}
  {{- if gt (len $hosts) 0 -}}
    {{- "custom" -}}
  {{- else -}}
    {{- "build" -}}
  {{- end -}}
{{- else if has $profile (list "review" "build" "custom") -}}
  {{- $profile -}}
{{- else -}}
  {{- fail (printf "pool %s: egressProfile must be review, build, or custom, got %q" .name $profile) -}}
{{- end -}}
{{- end -}}

{{- define "wheelhouse-yard.effectiveEgressHostsJson" -}}
{{- $profile := include "wheelhouse-yard.effectiveEgressProfile" . -}}
{{- $reviewHosts := list
    "api.anthropic.com"
    "api.openai.com"
    "chatgpt.com"
    "cloudcode-pa.googleapis.com"
    "daily-cloudcode-pa.googleapis.com"
    "autopush-cloudcode-pa.googleapis.com"
    "generativelanguage.googleapis.com"
-}}
{{- $buildHosts := concat $reviewHosts (list
    "claude.ai"
    "console.anthropic.com"
    "platform.claude.com"
    "auth.openai.com"
    ".chatgpt.com"
    ".openai.com"
    "antigravity.google"
    ".antigravity.google"
    "accounts.google.com"
    "auth.cloud.google.com"
    ".googleapis.com"
    "github.com"
    ".github.com"
    ".githubusercontent.com"
    "registry.npmjs.org"
    "crates.io"
    ".crates.io"
    "pypi.org"
    "files.pythonhosted.org"
) -}}
{{- $hosts := list -}}
{{- if eq $profile "review" -}}
  {{- $hosts = concat $reviewHosts (.extraEgressHosts | default list) | uniq -}}
{{- else if eq $profile "build" -}}
  {{- $hosts = concat $buildHosts (.extraEgressHosts | default list) | uniq -}}
{{- else -}}
  {{- $hosts = .egressHosts | default list -}}
{{- end -}}
{{- dict "hosts" $hosts | toJson -}}
{{- end -}}

{{- define "wheelhouse-yard.validateEgressInjectJson" -}}
{{- $allowed := list "anthropic" "codex" "google" -}}
{{- $label := .label -}}
{{- $raw := .providers -}}
{{- if and (not (kindIs "invalid" $raw)) (not (kindIs "slice" $raw)) -}}
  {{- fail (printf "%s: egressInject must be a list of providers (anthropic, codex, google)" $label) -}}
{{- end -}}
{{- $seen := dict -}}
{{- $out := list -}}
{{- range $item := ($raw | default list) -}}
  {{- $prov := toString $item -}}
  {{- if not (has $prov $allowed) -}}
    {{- fail (printf "%s: invalid egress inject provider %q (allowed: anthropic, codex, google)" $label $prov) -}}
  {{- end -}}
  {{- if hasKey $seen $prov -}}
    {{- fail (printf "%s: duplicate egress inject provider %q" $label $prov) -}}
  {{- end -}}
  {{- $_ := set $seen $prov true -}}
  {{- $out = append $out $prov -}}
{{- end -}}
{{- dict "inject" $out | toJson -}}
{{- end -}}

{{- define "wheelhouse-yard.effectiveEgressInjectJson" -}}
{{- $p := .pool -}}
{{- $root := .root -}}
{{- $globalRaw := (($root.Values.egressAuth | default dict).inject) -}}
{{- $_ := include "wheelhouse-yard.validateEgressInjectJson" (dict "label" "egressAuth.inject" "providers" $globalRaw) -}}
{{- $effective := $globalRaw | default list -}}
{{- if and (hasKey $p "egressInject") (not (kindIs "invalid" $p.egressInject)) -}}
  {{- $effective = $p.egressInject -}}
{{- end -}}
{{- include "wheelhouse-yard.validateEgressInjectJson" (dict "label" (printf "pool %s" $p.name) "providers" $effective) -}}
{{- end -}}

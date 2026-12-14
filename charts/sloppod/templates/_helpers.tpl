{{- define "sloppod.fullname" -}}
{{- if contains .Chart.Name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "sloppod.selectorLabels" -}}
app.kubernetes.io/name: sloppod
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: runtime
{{- end -}}

{{- define "sloppod.labels" -}}
{{ include "sloppod.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{- end -}}

{{- define "sloppod.sessionServiceAccount" -}}
{{ include "sloppod.fullname" . }}-session
{{- end -}}

{{- define "sloppod.serviceAccountName" -}}
{{ .Values.serviceAccount.name | default (include "sloppod.fullname" .) }}
{{- end -}}

{{- define "sloppod.caSecret" -}}
{{ include "sloppod.fullname" . }}-egress-ca
{{- end -}}

{{/*
The namespaces the runtime watches for the LiteLLM operator's resources (#461): litellm.namespaces, or the release's
own when it's unset. An empty list turns it off.
*/}}
{{- define "sloppod.litellmNamespaces" -}}
{{- if kindIs "invalid" .Values.litellm.namespaces -}}
{{- list .Release.Namespace | toJson -}}
{{- else -}}
{{- .Values.litellm.namespaces | toJson -}}
{{- end -}}
{{- end }}

{{/* The authorizer's Service: the full name, cut to leave room for its suffix within 63. */}}
{{- define "sloppod.authzName" -}}
{{- printf "%s-authz" (include "sloppod.fullname" . | trunc 57 | trimSuffix "-") -}}
{{- end -}}

{{/*
The runtime's replicas: 2 when the values have no `replicas`, as after `helm upgrade --reuse-values` from a chart
without it.
*/}}
{{- define "sloppod.replicas" -}}
{{- if hasKey .Values "replicas" -}}
{{- $r := toString .Values.replicas -}}
{{- if not (regexMatch "^[0-9]+$" $r) }}{{ fail (printf "replicas must be a whole number, not %q" $r) }}{{ end -}}
{{- $r -}}
{{- else -}}2{{- end -}}
{{- end -}}

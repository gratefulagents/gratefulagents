{{- define "grateful.labels" -}}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
app.kubernetes.io/part-of: {{ .Chart.Name }}
helm.sh/chart: {{ .Chart.Name }}-{{ .Chart.Version }}
{{- end }}

{{- define "grateful.serverSelector" -}}
app.kubernetes.io/name: grateful-server
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "grateful.postgresSelector" -}}
app.kubernetes.io/name: grateful-postgres
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "grateful.runnerNamespace" -}}
{{- .Values.runner.namespace | default (printf "%s-runners" .Release.Namespace) }}
{{- end }}

{{- define "grateful.image" -}}
{{- .image.repository }}:{{ .image.tag | default .chart.AppVersion }}
{{- end }}

{{- /* The secret the chart makes, and keeps across upgrades. */ -}}
{{- define "grateful.secret" -}}
{{- .Release.Name }}
{{- end }}

{{- define "grateful.serverUrl" -}}
http://{{ .Release.Name }}-server.{{ .Release.Namespace }}.svc.{{ .Values.clusterDomain }}:8080
{{- end }}

{{- /* What a hardened container may not do. */ -}}
{{- define "grateful.containerSecurity" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
capabilities:
  drop: [ALL]
{{- end }}

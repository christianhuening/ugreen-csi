{{/* The names of all objects are fixed: the driver's name allows only one installation in a cluster anyway. */}}

{{- define "ugreen-csi.driverName" -}}
ugreen-csi.huenix.de
{{- end }}

{{- define "ugreen-csi.labels" -}}
app.kubernetes.io/name: ugreen-csi
app.kubernetes.io/instance: {{ .Release.Name | quote }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ .Chart.Name }}-{{ .Chart.Version }}
{{- end }}

{{- define "ugreen-csi.image" -}}
{{ .Values.image.repository }}:{{ .Values.image.tag | default .Chart.AppVersion }}
{{- end }}

{{/* The driver's own directory on every node, below the kubelet's directory. */}}
{{- define "ugreen-csi.pluginDirectory" -}}
{{ .Values.kubeletDirectory }}/plugins/{{ include "ugreen-csi.driverName" . }}
{{- end }}

{{/* The options that the three sidecars with access to the Kubernetes API have in common. */}}
{{- define "ugreen-csi.sidecarOptions" -}}
- --csi-address=/csi/csi.sock
# The agent needs up to 60 seconds to say that a node could not be cut off. With less time than this, that message would
# never reach the user.
- --timeout=120s
# They elect a leader although there is one pod: on a node that has lost its network, an old pod may still run.
- --leader-election=true
# A sidecar ends when it could not renew its lease for so long. By default that is 10 seconds, and the API server of a
# small cluster sometimes takes longer. The price: a new pod waits up to about 80 seconds until the old one's lease ends.
- --leader-election-lease-duration=60s
- --leader-election-renew-deadline=45s
- --leader-election-retry-period=10s
- --v=2
{{- end }}

{{/* The securityContext of every container but the node plugin. */}}
{{- define "ugreen-csi.minimalRights" -}}
allowPrivilegeEscalation: false
capabilities:
  drop:
    - ALL
readOnlyRootFilesystem: true
{{- end }}

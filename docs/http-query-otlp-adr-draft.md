# Decision draft: export sampled HTTP auto-commit query spans

## Context

A client can trace an agent tool call but cannot link it to the query Relate
executes. The HTTP Query API can start sending a response before query execution
finishes. Finishing a server span at the response head would miss that work.

## Decision

Keep tracing off unless the operator configures a loopback OTLP/HTTP traces
endpoint. When an admitted POST reaches auto-commit execution with a valid,
sampled W3C `traceparent`, record one server span with the incoming trace ID and
parent ID and a new span ID. Requests without a valid sampled parent run as usual.
The span covers the request from the start of admission through the response's
final write. Record the HTTP status when known and distinguish an in-band query
failure from a failed write. A write failure alone does not identify its cause.

Build the OTLP JSON payload from a fixed set of fields. Cypher, parameters, rows,
error text, concrete URLs, auth, baggage and tracestate never enter the exporter.
Send from a single background worker with a bounded queue and HTTP timeout.
Saturation and export failures can lose spans but cannot change query processing
or the HTTP response. Export is best effort; process exit does not promise a
flush. The exporter uses the HTTP client already pinned by the workspace.

## Alternatives considered

- Instrument the engine. It does not own HTTP response finalization and would
  put transport concerns into embedded and other engine callers.
- Install an OpenTelemetry SDK and instrument across all surfaces. This slice
  needs one inbound context parser and one OTLP wire format. A wider integration
  can revisit SDK adoption if it adds propagation or signals beyond this route.
- Export inline. Collector availability would become part of the query path.

## Consequences

This gives a synthetic or production client a server-side span for a sampled
HTTP auto-commit query. It does not expose query text, mint root spans, classify
timeouts or disconnects separately, or trace managed transactions, discovery,
MCP, Bolt or embedded calls. Only a local collector can receive these spans;
forwarding from the collector is an operator decision.

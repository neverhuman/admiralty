import { useEffect, useState } from 'react';
import { fetchRunEvents, type HarnessAgentEvent } from '../orders/api';
import {
  appendBoundedTranscript,
  MAX_TRANSCRIPT_BYTES,
  type BoundedTranscriptState,
} from '../orders/store';

function describePayload(event: HarnessAgentEvent): string {
  const p = event.payload;
  switch (p.kind) {
    case 'session_started':
      return `Session ${p.provider_session_id} (${p.observed_model ?? 'model pending'})`;
    case 'text_delta':
      return p.text;
    case 'reasoning_delta':
      return `[reasoning] ${p.summary}`;
    case 'tool_started':
      return `[tool start] ${p.tool_name}`;
    case 'tool_finished':
      return `[tool ${p.ok ? 'ok' : 'failed'}] ${p.tool_name}`;
    case 'approval_requested':
      return `[approval] ${p.description}`;
    case 'rate_limited':
      return `[rate limited] ${p.detail}`;
    case 'usage_observed':
      return `[usage] in=${p.usage.input_tokens} out=${p.usage.output_tokens}`;
    case 'checkpoint':
      return `[checkpoint] ${p.label}`;
    case 'completed':
      return `[completed ok=${String(p.ok)}] ${p.summary ?? ''}`;
    case 'failed':
      return `[failed ${p.reason}] ${p.detail}`;
    case 'cancelled':
      return `[cancelled] ${p.detail}`;
    case 'raw':
      return `[${p.stream}] ${p.line}`;
  }
}

export function RunTranscriptDrawer({
  runId,
  token,
  onClose,
}: {
  runId: string;
  token?: string;
  onClose: () => void;
}) {
  const [buffer, setBuffer] = useState<BoundedTranscriptState>({
    events: [],
    retainedBytes: 0,
    evictedCount: 0,
  });
  const [status, setStatus] = useState<'loading' | 'loaded' | 'error'>('loading');
  const [errorText, setErrorText] = useState('');

  useEffect(() => {
    const ac = new AbortController();
    setStatus('loading');
    setErrorText('');
    setBuffer({ events: [], retainedBytes: 0, evictedCount: 0 });
    void fetchRunEvents(runId, 0, token, ac.signal)
      .then((page) => {
        if (ac.signal.aborted) return;
        setBuffer((prev) => appendBoundedTranscript(prev, page.events, MAX_TRANSCRIPT_BYTES));
        setStatus('loaded');
      })
      .catch((err) => {
        if (ac.signal.aborted) return;
        setErrorText(err instanceof Error ? err.message : 'Unable to load transcript');
        setStatus('error');
      });
    return () => ac.abort();
  }, [runId, token]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  return (
    <div
      className="harness-drawer-backdrop"
      role="presentation"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <section
        className="harness-drawer"
        role="dialog"
        aria-modal="true"
        aria-labelledby="transcript-drawer-title"
      >
        <div className="harness-panel-head">
          <div>
            <h2 id="transcript-drawer-title">Run transcript: {runId}</h2>
            <small>
              Retained: {(buffer.retainedBytes / 1024).toFixed(1)} KiB / 256.0 KiB cap
              {buffer.evictedCount > 0 ? ` (${buffer.evictedCount} older events evicted)` : ''}
            </small>
          </div>
          <button type="button" className="secondary-button" onClick={onClose}>
            Close transcript
          </button>
        </div>

        {status === 'loading' && <div className="loading-card">Loading bounded transcript…</div>}
        {status === 'error' && (
          <div className="error-banner" role="alert">
            <span>Transcript unavailable</span>
            <span>{errorText}</span>
          </div>
        )}
        {status === 'loaded' && (
          <div className="harness-drawer-log" role="log" aria-label="Normalized agent events">
            {buffer.events.length === 0 ? (
              <div className="empty-state">No normalized events recorded for this run.</div>
            ) : (
              buffer.events.map((ev) => (
                <div className="harness-log-line" key={ev.seq}>
                  <strong>#{ev.seq}</strong> <code>{ev.observed_utc}</code> · {describePayload(ev)}
                </div>
              ))
            )}
          </div>
        )}
      </section>
    </div>
  );
}

import { formatMicroUsd, type HarnessOrderDetailResponse } from './api';

export function CostTab({ detail }: { detail: HarnessOrderDetailResponse }) {
  let inputTokens = 0n;
  let cachedTokens = 0n;
  let outputTokens = 0n;
  let reasoningTokens = 0n;
  let knownCostMicroUsd = 0n;
  let allCostsKnown = detail.attempts.length > 0;

  for (const att of detail.attempts) {
    inputTokens += BigInt(att.usage.input_tokens || '0');
    cachedTokens += BigInt(att.usage.cached_input_tokens || '0');
    outputTokens += BigInt(att.usage.output_tokens || '0');
    reasoningTokens += BigInt(att.usage.reasoning_output_tokens || '0');
    if (att.usage.cost_known && att.usage.cost_microusd !== null && att.usage.cost_microusd !== undefined) {
      knownCostMicroUsd += BigInt(att.usage.cost_microusd);
    } else {
      allCostsKnown = false;
    }
  }

  return (
    <div className="harness-view">
      <section className="harness-panel" aria-label="Token and cost summary">
        <div className="harness-panel-head">
          <h3>Observed token &amp; cost accounting</h3>
        </div>
        <div className="harness-card-grid">
          <article className="harness-subcard">
            <small>Input tokens (cached)</small>
            <strong>
              {inputTokens.toLocaleString()} ({cachedTokens.toLocaleString()} cached)
            </strong>
            <small>Budget cap: {BigInt(detail.order.spec.budget.max_input_tokens).toLocaleString()}</small>
          </article>
          <article className="harness-subcard">
            <small>Output tokens (reasoning)</small>
            <strong>
              {outputTokens.toLocaleString()} ({reasoningTokens.toLocaleString()} reasoning)
            </strong>
            <small>Budget cap: {BigInt(detail.order.spec.budget.max_output_tokens).toLocaleString()}</small>
          </article>
          <article className="harness-subcard">
            <small>Observed cost</small>
            <strong>
              {detail.attempts.length === 0
                ? 'Unknown (no attempts yet)'
                : allCostsKnown
                  ? formatMicroUsd(knownCostMicroUsd.toString(), true)
                  : `Unknown (${formatMicroUsd(knownCostMicroUsd.toString(), true)} partial)`}
            </strong>
            <small>
              Budget ceiling: {formatMicroUsd(detail.order.spec.budget.max_cost_microusd, true)}
            </small>
          </article>
        </div>
      </section>

      <section className="harness-panel" aria-label="Per-attempt cost breakdown">
        <div className="harness-panel-head">
          <h3>Per-attempt usage breakdown</h3>
        </div>
        {detail.attempts.length === 0 ? (
          <div className="empty-state">No attempt usage recorded yet.</div>
        ) : (
          <div className="harness-table-scroll">
            <table className="harness-table">
              <thead>
                <tr>
                  <th scope="col">Attempt</th>
                  <th scope="col">Profile</th>
                  <th scope="col">Input</th>
                  <th scope="col">Output</th>
                  <th scope="col">Observed cost</th>
                </tr>
              </thead>
              <tbody>
                {detail.attempts.map((att) => (
                  <tr key={att.attempt_id}>
                    <td>{att.attempt_id}</td>
                    <td>{att.profile_id}</td>
                    <td>{BigInt(att.usage.input_tokens || '0').toLocaleString()}</td>
                    <td>{BigInt(att.usage.output_tokens || '0').toLocaleString()}</td>
                    <td>{formatMicroUsd(att.usage.cost_microusd, att.usage.cost_known)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>
    </div>
  );
}

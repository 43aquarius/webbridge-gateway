// Execution Context: MAIN world (page JavaScript context).
// Responsibilities: intercept window.fetch SSE streams from local mock_web_server.
(function () {
  if (window.__wbMockHookInstalled) return;
  window.__wbMockHookInstalled = true;

  const origFetch = window.fetch;
  window.fetch = async function (input, init) {
    const url = typeof input === 'string' ? input : (input && input.url) || '';
    const res = await origFetch.apply(this, arguments);
    if (url.includes('/api/mock/completion') && res && res.body) {
      const turnId = window.__WB_ACTIVE_TURN_ID__ || '';
      const eventName = window.__WB_CHANNEL_EVENT__;
      const clone = res.clone();
      let seq = 1;
      const emit = (kind, text, error) => {
        if (!eventName || !turnId) return;
        window.dispatchEvent(new CustomEvent(eventName, {
          detail: { turn_id: turnId, seq: seq++, kind, text: text || '', error: error || '' }
        }));
      };
      (async () => {
        try {
          const reader = clone.body.getReader();
          const dec = new TextDecoder();
          let buf = '';
          while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            buf += dec.decode(value, { stream: true });
            const lines = buf.split('\n');
            buf = lines.pop() || '';
            for (const line of lines) {
              if (!line.startsWith('data:')) continue;
              const raw = line.slice(5).trim();
              if (!raw) continue;
              const obj = JSON.parse(raw);
              if (obj.type === 'delta') emit('text', obj.text);
              if (obj.type === 'done') emit('done', '');
            }
          }
        } catch (err) {
          emit('error', '', String(err));
        }
      })();
    }
    return res;
  };
})();

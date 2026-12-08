(function () {
  if (window.__wbDeepseekHookInstalled) return;
  window.__wbDeepseekHookInstalled = true;

  const origFetch = window.fetch;
  window.fetch = async function (input, init) {
    const url = typeof input === 'string' ? input : (input && input.url) || '';
    const method = (init && init.method ? init.method : 'GET').toUpperCase();
    const res = await origFetch.apply(this, arguments);

    if (method === 'POST' && url.includes('/api/v0/chat/completion')) {
      const turnId = window.__WB_ACTIVE_TURN_ID__ || '';
      const eventName = window.__WB_CHANNEL_EVENT__;
      let seq = 1;
      const emit = (kind, text, error) => {
        if (!eventName || !turnId) return;
        window.dispatchEvent(new CustomEvent(eventName, {
          detail: { turn_id: turnId, seq: seq++, kind, text: text || '', error: error || '' }
        }));
      };

      if (res.status === 429) {
        emit('rate_limited', '', 'HTTP 429 from DeepSeek completion');
        return res;
      }
      if (!res.ok || !res.body) {
        emit('error', '', 'HTTP ' + res.status);
        return res;
      }

      const clone = res.clone();
      (async () => {
        let finished = false;
        let currentPath = '';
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
              if (!raw || raw === '[DONE]') continue;
              let obj;
              try { obj = JSON.parse(raw); } catch (_) { continue; }
              if (typeof obj.p === 'string') currentPath = obj.p;
              if (typeof obj.v === 'string') {
                if (currentPath.includes('thinking')) emit('thinking', obj.v);
                else emit('text', obj.v);
              } else if (Array.isArray(obj.v)) {
                for (const item of obj.v) {
                  if (item && item.p === 'response/status' && item.v === 'FINISHED') {
                    finished = true;
                  } else if (item && typeof item.v === 'string') {
                    if (String(item.p || '').includes('thinking')) emit('thinking', item.v);
                    else if (String(item.p || '').includes('content')) emit('text', item.v);
                  }
                }
              } else if (obj.choices && obj.choices[0] && obj.choices[0].delta) {
                const d = obj.choices[0].delta;
                if (d.reasoning_content) emit('thinking', d.reasoning_content);
                if (d.content) emit('text', d.content);
              }
            }
          }
          emit('done', '');
          void finished;
        } catch (err) {
          emit('error', '', String(err));
        }
      })();
    }
    return res;
  };
})();

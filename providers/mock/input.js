// Execution Context: injected alongside hook.js in the page DOM world (compatible with isolated world).
// Responsibilities: focus input, capture-phase Enter fallback, explicit submit, attachment & chat readiness checks.
(function () {
  function attachMockEnterFallback() {
    if (window.__wbMockEnterFallbackAttached) return;
    window.__wbMockEnterFallbackAttached = true;
    document.addEventListener(
      'keydown',
      (e) => {
        if (e.isComposing || e.key !== 'Enter' || e.shiftKey || e.ctrlKey || e.metaKey || e.altKey) {
          return;
        }
        const ta = document.getElementById('chat-input') || document.querySelector('textarea');
        if (!ta) return;
        setTimeout(() => {
          const cur = document.getElementById('chat-input') || document.querySelector('textarea') || ta;
          if (String(cur.value || '').trim().length > 0) {
            const btn = document.getElementById('send-btn');
            if (btn) btn.click();
          }
        }, 120);
      },
      true
    );
  }

  window.__wbFocusInput = function () {
    const ta = document.getElementById('chat-input');
    if (!ta) return false;
    ta.focus();
    attachMockEnterFallback();
    return true;
  };

  window.__wbSubmitInput = function () {
    const btn = document.getElementById('send-btn');
    if (btn) {
      btn.click();
      return true;
    }
    return false;
  };

  window.__wbIsInputEmpty = function () {
    const ta = document.getElementById('chat-input');
    if (!ta) return true;
    return String(ta.value || '').trim().length === 0;
  };

  window.__wbIsChatReady = function () {
    const ta = document.getElementById('chat-input');
    return Boolean(ta && ta.offsetWidth > 0 && ta.offsetHeight > 0);
  };

  window.__wbClickStop = function () {
    const btn = document.getElementById('stop-btn');
    if (btn && btn.offsetParent !== null) {
      btn.click();
      return true;
    }
    return false;
  };

  window.__wbWaitAttachmentReady = function (filename) {
    if (!window.__mockAttachmentReady) return false;
    if (filename && window.__mockAttachmentName && window.__mockAttachmentName !== filename) {
      return false;
    }
    return true;
  };

  window.__wbNewChat = function () {
    const btn = document.getElementById('new-chat-btn');
    if (btn) {
      btn.click();
      return true;
    }
    return false;
  };
})();

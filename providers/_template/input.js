// Execution Context: page DOM world (compatible with isolated world).
// Template input.js for custom providers.
(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
  }

  function findEditor() {
    for (const sel of ['textarea', 'div[contenteditable="true"]', '[role="textbox"]']) {
      const el = document.querySelector(sel);
      if (isVisible(el)) return el;
    }
    return null;
  }

  window.__wbFocusInput = function () {
    const el = findEditor();
    if (!el) return false;
    el.focus();
    return true;
  };

  window.__wbSubmitInput = function () {
    const btn = document.querySelector('button[type="submit"]');
    if (isVisible(btn)) {
      btn.click();
      return true;
    }
    return false;
  };

  window.__wbIsInputEmpty = function () {
    const el = findEditor();
    if (!el) return true;
    const txt = el.tagName === 'TEXTAREA' ? el.value : el.innerText || el.textContent;
    return String(txt || '').trim().length === 0;
  };

  window.__wbIsChatReady = function () {
    return Boolean(findEditor());
  };

  window.__wbClickStop = function () {
    return false;
  };

  window.__wbWaitAttachmentReady = function () {
    return true;
  };

  window.__wbNewChat = function () {
    return false;
  };
})();

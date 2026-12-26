// Execution Context: injected alongside hook.js in the page DOM world.
// Responsibilities: visible ProseMirror editor lookup, safe Range clearing, submit fallback,
// attachment readiness, stop, and new-chat helpers for ChatGPT Web (chatgpt.com).
(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
  }

  function isButtonEnabled(el) {
    if (!isVisible(el)) return false;
    if (el.disabled) return false;
    if (el.getAttribute('aria-disabled') === 'true') return false;
    return true;
  }

  function findEditor() {
    const selectors = [
      'div#prompt-textarea[contenteditable="true"]',
      'div.ProseMirror[contenteditable="true"]',
      'div[contenteditable="true"][role="textbox"]',
      'textarea#prompt-textarea',
      'div[contenteditable="true"]',
      'textarea',
    ];
    for (const sel of selectors) {
      const nodes = document.querySelectorAll(sel);
      for (const el of nodes) {
        if (isVisible(el)) return el;
      }
    }
    return null;
  }

  function getEditorText(el) {
    if (!el) return '';
    if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
      return String(el.value || '').trim();
    }
    return String(el.innerText || el.textContent || '').trim();
  }

  function clearEditor(el) {
    if (!el) return false;
    if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
      const proto =
        el.tagName === 'TEXTAREA'
          ? window.HTMLTextAreaElement && window.HTMLTextAreaElement.prototype
          : window.HTMLInputElement && window.HTMLInputElement.prototype;
      const setter = proto && Object.getOwnPropertyDescriptor(proto, 'value');
      if (setter && typeof setter.set === 'function') {
        setter.set.call(el, '');
      } else {
        el.value = '';
      }
      el.dispatchEvent(new Event('input', { bubbles: true }));
      return true;
    }
    el.focus();
    try {
      const sel = window.getSelection();
      if (sel) {
        const range = document.createRange();
        range.selectNodeContents(el);
        sel.removeAllRanges();
        sel.addRange(range);
        document.execCommand('delete', false, null);
      }
    } catch (_) {}
    return true;
  }

  window.__wbFocusInput = function () {
    if (typeof window.__wbEnsureChatgptHook === 'function') window.__wbEnsureChatgptHook();
    const el = findEditor();
    if (!el) return false;
    el.scrollIntoView({ block: 'center', behavior: 'instant' });
    el.focus();
    return true;
  };

  window.__wbClearInput = function () {
    const el = findEditor();
    if (!el) return false;
    if (getEditorText(el).length === 0) return true;
    return clearEditor(el);
  };

  window.__wbSubmitInput = function () {
    if (typeof window.__wbEnsureChatgptHook === 'function') window.__wbEnsureChatgptHook();
    const directSelectors = [
      'button[data-testid="send-button"]',
      'button[aria-label="Send prompt"]',
      'button[aria-label*="Send"]',
      'button[aria-label*="发送"]',
    ];
    for (const sel of directSelectors) {
      const nodes = document.querySelectorAll(sel);
      for (const el of nodes) {
        if (isButtonEnabled(el)) {
          el.click();
          return true;
        }
      }
    }
    return false;
  };

  window.__wbIsInputEmpty = function () {
    const el = findEditor();
    if (!el) return true;
    return getEditorText(el).length === 0;
  };

  window.__wbIsChatReady = function () {
    const el = findEditor();
    return Boolean(el && isVisible(el));
  };

  window.__wbClickStop = function () {
    const direct =
      document.querySelector('button[data-testid="stop-button"]') ||
      document.querySelector('button[aria-label*="Stop"]') ||
      document.querySelector('button[aria-label*="停止"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
    return false;
  };

  window.__wbWaitAttachmentReady = function (filename) {
    const bodyText = (document.body && document.body.innerText) || '';
    if (/uploading|上传中|解析中/i.test(bodyText)) return false;
    const rawName = String(filename || '').trim();
    const stemName = rawName.replace(/\.[^./\\]+$/, '');
    if (rawName && (bodyText.includes(rawName) || (stemName && bodyText.includes(stemName)))) {
      const sendBtn = document.querySelector('button[data-testid="send-button"]');
      return !sendBtn || isButtonEnabled(sendBtn);
    }
    const chips = document.querySelectorAll('[data-testid*="attachment"], [class*="attachment"], [class*="file"]');
    return chips.length > 0;
  };

  window.__wbNewChat = function () {
    const direct =
      document.querySelector('a[data-testid="create-new-chat-button"]') ||
      document.querySelector('button[data-testid="create-new-chat-button"]') ||
      document.querySelector('a[aria-label*="New chat"]') ||
      document.querySelector('button[aria-label*="New chat"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
    return false;
  };
})();

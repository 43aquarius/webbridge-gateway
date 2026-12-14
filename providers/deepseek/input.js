// Execution Context: injected alongside hook.js in the page DOM world (compatible with isolated world).
// Responsibilities: DOM focus, explicit submit fallback, attachment readiness, and new-chat readiness checks.
// Do NOT place fetch/XMLHttpRequest or native DOM prototype overrides here; keep them in hook.js (MAIN world).
(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
  }

  function findEditor() {
    const selectors = ['textarea', 'div[contenteditable="true"]', '[role="textbox"]'];
    for (const sel of selectors) {
      const el = document.querySelector(sel);
      if (isVisible(el)) return el;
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

  window.__wbFocusInput = function () {
    const el = findEditor();
    if (!el) return false;
    el.focus();
    return true;
  };

  window.__wbSubmitInput = function () {
    const btns = document.querySelectorAll('div[role="button"], button');
    for (const el of btns) {
      if (!isVisible(el)) continue;
      const label = (
        el.getAttribute('aria-label') ||
        el.getAttribute('title') ||
        el.textContent ||
        ''
      )
        .trim()
        .toLowerCase();
      if (label === '发送' || label === 'send') {
        el.click();
        return true;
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
    const btns = document.querySelectorAll('div[role="button"], button');
    for (const el of btns) {
      if (el.offsetParent === null) continue;
      const label = (el.getAttribute('aria-label') || el.textContent || '').toLowerCase();
      if (label.includes('stop') || label.includes('停止')) {
        el.click();
        return true;
      }
    }
    return false;
  };

  window.__wbWaitAttachmentReady = function (filename) {
    const bodyText = (document.body && document.body.innerText) || '';
    const hasUploading = /上传中|解析中|uploading|parsing/i.test(bodyText);
    if (hasUploading) return false;
    const rawName = String(filename || '').trim();
    const stemName = rawName.replace(/\.[^./\\]+$/, '');
    if (rawName && (bodyText.includes(rawName) || (stemName && bodyText.includes(stemName)))) {
      return true;
    }
    const chips = document.querySelectorAll('[class*="file"], [class*="attachment"], [class*="upload"]');
    return chips.length > 0;
  };

  window.__wbNewChat = function () {
    const btns = document.querySelectorAll('div[role="button"], button, a');
    for (const el of btns) {
      if (el.offsetParent === null) continue;
      const label = (el.getAttribute('aria-label') || el.textContent || '').trim().toLowerCase();
      if (label === '开启新对话' || label === '新对话' || label === 'new chat') {
        el.click();
        return true;
      }
    }
    return false;
  };
})();

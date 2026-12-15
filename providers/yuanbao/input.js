// Execution Context: injected alongside hook.js in the page DOM world (compatible with isolated world).
// Responsibilities: DOM focus, popup dismissal, capture-phase Enter fallback, explicit submit,
// attachment readiness detection, and new-chat readiness checks.
// Do NOT place fetch/XMLHttpRequest or native DOM prototype overrides here; keep them in hook.js (MAIN world).
(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
  }

  function findEditor() {
    const selectors = [
      '.ql-editor[contenteditable="true"]',
      'div[contenteditable="true"]',
      'textarea',
    ];
    for (const sel of selectors) {
      const el = document.querySelector(sel);
      if (isVisible(el)) return el;
    }
    return null;
  }

  function getEditorText(editor) {
    if (!editor) return '';
    if (editor.tagName === 'TEXTAREA' || editor.tagName === 'INPUT') {
      return String(editor.value || '').trim();
    }
    return String(editor.innerText || editor.textContent || '').trim();
  }

  function dismissGuidePopups() {
    const candidates = document.querySelectorAll('button, div[role="button"], span[role="button"]');
    for (const el of candidates) {
      if (!isVisible(el)) continue;
      const txt = (el.textContent || '').trim();
      if (txt === '我知道了' || txt === '知道了' || txt === '跳过引导' || txt === '暂不开启') {
        try {
          el.click();
        } catch (_) {}
      }
    }
  }

  function clickSendButton() {
    const direct =
      document.querySelector('#yuanbao-send-btn') ||
      document.querySelector('[class*="SendButton_sendButton"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
    const btns = document.querySelectorAll('button, div[role="button"]');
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
  }

  // Capture-phase Enter fallback on document so Quill (.ql-editor) bubble handlers cannot swallow it.
  function attachEnterFallback() {
    if (window.__wbYuanbaoEnterFallbackAttached) return;
    window.__wbYuanbaoEnterFallbackAttached = true;
    document.addEventListener(
      'keydown',
      (e) => {
        if (e.isComposing || e.key !== 'Enter' || e.shiftKey || e.ctrlKey || e.metaKey || e.altKey) {
          return;
        }
        const editor = findEditor();
        if (!editor) return;
        const active = document.activeElement;
        if (active && active !== editor && !editor.contains(active)) {
          return;
        }
        setTimeout(() => {
          const remaining = getEditorText(findEditor() || editor);
          if (remaining.length > 0) {
            clickSendButton();
          }
        }, 120);
      },
      true
    );
  }

  window.__wbFocusInput = function () {
    dismissGuidePopups();
    const el = findEditor();
    if (!el) return false;
    el.scrollIntoView({ block: 'center', behavior: 'instant' });
    el.focus();
    attachEnterFallback();
    return true;
  };

  window.__wbSubmitInput = function () {
    return clickSendButton();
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

  function hasUsableFileInput() {
    const inputs = document.querySelectorAll('input[type="file"]');
    for (const inp of inputs) {
      if ((inp.getAttribute('accept') || '').trim().length > 0 && (!inp.files || inp.files.length === 0)) {
        return true;
      }
    }
    return false;
  }

  function clearStaleFileInputs() {
    const inputs = document.querySelectorAll('input[type="file"]');
    for (const inp of inputs) {
      if ((inp.getAttribute('accept') || '').trim().length > 0 && inp.files && inp.files.length > 0) {
        try {
          inp.value = '';
          inp.remove();
        } catch (_) {}
      }
    }
  }

  window.__wbPrepareAttachmentInput = async function () {
    clearStaleFileInputs();
    if (hasUsableFileInput()) {
      return true;
    }
    if (typeof window.__wbEnsureFileInputMounted === 'function') {
      try {
        return Boolean(await window.__wbEnsureFileInputMounted());
      } catch (_) {
        return hasUsableFileInput();
      }
    }
    return hasUsableFileInput();
  };

  window.__wbClickStop = function () {
    const direct =
      document.querySelector('#yuanbao-stop-btn') ||
      document.querySelector('[class*="StopButton"]');
    if (direct && isVisible(direct)) {
      direct.click();
      return true;
    }
    const btns = document.querySelectorAll('button, div[role="button"]');
    for (const el of btns) {
      if (!isVisible(el)) continue;
      const label = (
        el.getAttribute('aria-label') ||
        el.getAttribute('title') ||
        el.textContent ||
        ''
      ).toLowerCase();
      if (label.includes('停止') || label.includes('暂停') || label.includes('stop')) {
        el.click();
        return true;
      }
    }
    return false;
  };

  window.__wbWaitAttachmentReady = function (filename) {
    const bodyText = (document.body && document.body.innerText) || '';
    const hasLoading = /上传中|解析中|读取中|uploading|parsing/i.test(bodyText);
    if (hasLoading) return false;

    const rawName = String(filename || '').trim();
    const stemName = rawName.replace(/\.[^./\\]+$/, '');
    if (rawName && (bodyText.includes(rawName) || (stemName && bodyText.includes(stemName)))) {
      return true;
    }

    const chips = document.querySelectorAll(
      '[class*="FileList_inputFileListItem"], [class*="FileCard"], [class*="Attachment"], [class*="upload-file"], [class*="file-item"]'
    );
    return chips.length > 0;
  };

  window.__wbNewChat = function () {
    const btns = document.querySelectorAll('button, div[role="button"], a');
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
      if (label === '新建对话' || label === '开启新对话' || label === '新对话' || label === 'new chat') {
        el.click();
        return true;
      }
    }
    return false;
  };
})();

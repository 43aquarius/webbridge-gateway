(function () {
  function isVisible(el) {
    return !!(el && el.offsetWidth > 0 && el.offsetHeight > 0);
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

  function attachEnterFallback(editor) {
    if (!editor || editor.__wbEnterFallbackAttached) return;
    editor.__wbEnterFallbackAttached = true;
    editor.addEventListener('keydown', (e) => {
      if (e.isComposing || e.key !== 'Enter' || e.shiftKey || e.ctrlKey || e.metaKey || e.altKey) {
        return;
      }
      setTimeout(() => {
        const remaining = (editor.innerText || editor.textContent || '').trim();
        if (remaining.length > 0) {
          clickSendButton();
        }
      }, 120);
    });
  }

  window.__wbFocusInput = function () {
    dismissGuidePopups();
    const selectors = [
      '.ql-editor[contenteditable="true"]',
      'div[contenteditable="true"]',
      'textarea',
    ];
    for (const sel of selectors) {
      const el = document.querySelector(sel);
      if (isVisible(el)) {
        el.scrollIntoView({ block: 'center', behavior: 'instant' });
        el.focus();
        attachEnterFallback(el);
        return true;
      }
    }
    return false;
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
    if (filename && bodyText.includes(filename)) return true;
    const chips = document.querySelectorAll(
      '[class*="FileCard"], [class*="Attachment"], [class*="upload-file"], [class*="file-item"]'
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

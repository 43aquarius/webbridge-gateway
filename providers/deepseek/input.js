window.__wbFocusInput = function () {
  const selectors = ['textarea', 'div[contenteditable="true"]', '[role="textbox"]'];
  for (const sel of selectors) {
    const el = document.querySelector(sel);
    if (el && el.offsetWidth > 0 && el.offsetHeight > 0) {
      el.focus();
      return true;
    }
  }
  return false;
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
  if (filename && bodyText.includes(filename)) return true;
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

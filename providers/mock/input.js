window.__wbFocusInput = function () {
  const ta = document.getElementById('chat-input');
  if (!ta) return false;
  ta.focus();
  return true;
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

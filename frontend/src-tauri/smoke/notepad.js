(async () => {
  const invoke = (command, args) => window.__TAURI_INTERNALS__.invoke(command, args);
  const wait = async (check, label) => {
    for (let i = 0; i < 160; i++) { const result = await check(); if (result) return result; await new Promise(resolve => setTimeout(resolve, 125)); }
    throw new Error(`Timed out: ${label}`);
  };
  const click = label => {
    const button = [...document.querySelectorAll('button')].find(button => button.textContent.trim() === label);
    if (!button) throw new Error(`Missing button: ${label}`);
    button.click();
  };
  try {
    const phase = sessionStorage.getItem('notepad-smoke-phase');
    if (phase === 'finished') return;
    await invoke('notepad_smoke_report', { report: { ok: false, phase: 'starting' } });
    await new Promise(resolve => setTimeout(resolve, 2000));
    const onboarding = await invoke('get_onboarding_status');
    if (!onboarding?.completed) {
      const button = await wait(() => [...document.querySelectorAll('button')].find(button =>
        button.textContent.trim() === 'Use notes only' && Object.keys(button).some(key => key.startsWith('__reactProps$'))), 'hydrated notes-only setup');
      button.click();
      await wait(async () => (await invoke('get_onboarding_status'))?.completed, 'notes-only setup acknowledgment');
      return;
    }
    await wait(() => document.querySelector('[aria-label="Meeting title"]') || [...document.querySelectorAll('button')].find(button => button.textContent.trim() === 'New meeting'), 'workspace');
    const restartMeeting = localStorage.getItem('notepad-smoke-restart');
    if (phase === 'reopen' || (!phase && restartMeeting)) {
      const restarted = phase !== 'reopen';
      const id = restarted ? restartMeeting : sessionStorage.getItem('notepad-smoke-meeting');
      await wait(() => document.querySelector('[aria-label="Meeting title"]'), 'reopened notes');
      const stored = await invoke('api_get_meeting_notes', { meetingId: id });
      if (!stored.notes_json.includes('Native notepad persistence — 日本語')) throw new Error('Reopened notes lost acknowledged content');
      for (const name of ['smoke-screenshot.png', 'smoke-file.png']) {
        await wait(() => document.querySelector(`section[aria-label="My notes"] img[alt="${name}"]`)?.naturalWidth === 64, `${name} preview after reload`);
      }
      if (restarted) localStorage.removeItem('notepad-smoke-restart');
      else localStorage.setItem('notepad-smoke-restart', id);
      await invoke('notepad_smoke_report', { report: { ok: true, native_webview: true, model_free_onboarding: true, save_and_reload: true, draft_switch: true, image_paste_and_reload: true, image_file_selection: true, image_undo_redo: true, app_restart: restarted, meeting_id: id, revision: stored.revision } });
      sessionStorage.setItem('notepad-smoke-phase', 'finished');
      return;
    }
    const previousMeeting = sessionStorage.getItem('workspace_meeting_id');
    await wait(() => [...document.querySelectorAll('button')].some(button => button.textContent.trim() === 'New meeting' && Object.keys(button).some(key => key.startsWith('__reactProps$'))), 'hydrated new-meeting button');
    click('New meeting');
    await wait(() => sessionStorage.getItem('workspace_meeting_id') && sessionStorage.getItem('workspace_meeting_id') !== previousMeeting, 'test draft');
    const title = await wait(() => document.querySelector('[aria-label="Meeting title"]'), 'draft title');
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(title, 'Native smoke notes');
    title.dispatchEvent(new Event('input', { bubbles: true }));
    const editor = await wait(() => document.querySelector('section[aria-label="My notes"] [contenteditable="true"]'), 'BlockNote editor');
    editor.focus();
    document.execCommand('insertText', false, 'Native notepad persistence — 日本語');
    const canvas = document.createElement('canvas');
    canvas.width = 64;
    canvas.height = 40;
    const context = canvas.getContext('2d');
    context.fillStyle = '#218465';
    context.fillRect(0, 0, 64, 40);
    const png = await new Promise(resolve => canvas.toBlob(resolve, 'image/png'));
    const clipboardData = new DataTransfer();
    clipboardData.items.add(new File([png], 'smoke-screenshot.png', { type: 'image/png' }));
    clipboardData.setData('text/html', '<img src="https://example.com/clipboard-alternative.png">');
    editor.dispatchEvent(new ClipboardEvent('paste', { clipboardData, bubbles: true, cancelable: true }));
    const id = sessionStorage.getItem('workspace_meeting_id');
    sessionStorage.setItem('notepad-smoke-meeting', id);
    window.dispatchEvent(new KeyboardEvent('keydown', { key: 's', metaKey: true, bubbles: true }));
    await wait(async () => {
      const doc = await invoke('api_get_meeting_notes', { meetingId: id });
      if (!doc?.notes_json?.includes('meetily-image://')) return false;
      if (!doc.notes_json.includes('Native notepad persistence — 日本語') || doc.notes_json.includes('clipboard-alternative.png')) throw new Error('Image paste changed the surrounding text or inserted a remote URL');
      if (!doc.notes_markdown?.includes('](meetily-image://')) throw new Error('Markdown projection did not retain the image reference');
      return doc.revision > 0;
    }, 'acknowledged native save including image');
    await wait(() => document.querySelector('section[aria-label="My notes"] img[alt="smoke-screenshot.png"]')?.naturalWidth === 64, 'pasted image preview');

    if (!window.ProseMirror.commands.undo() || !editor.textContent.includes('Native notepad persistence — 日本語')) throw new Error('Image undo changed surrounding text');
    await wait(() => !document.querySelector('section[aria-label="My notes"] img[alt="smoke-screenshot.png"]'), 'image undo');
    if (!window.ProseMirror.commands.redo()) throw new Error('Image redo failed');
    await wait(() => document.querySelector('section[aria-label="My notes"] img[alt="smoke-screenshot.png"]')?.naturalWidth === 64, 'image redo');

    const picker = document.querySelector('section[aria-label="My notes"] input[type="file"]');
    if (!picker) throw new Error('Image picker missing');
    const originalClick = picker.click;
    picker.click = () => {
      const files = new DataTransfer();
      files.items.add(new File([png], 'smoke-file.png', { type: 'image/png' }));
      picker.files = files.files;
      picker.dispatchEvent(new Event('change', { bubbles: true }));
    };
    try { document.querySelector('button[aria-label="Insert image"]').click(); }
    finally { picker.click = originalClick; }
    click('New meeting');
    await wait(() => sessionStorage.getItem('workspace_meeting_id') !== id, 'second draft');
    const first = await invoke('api_get_meeting_notes', { meetingId: id });
    if (!first.notes_json.includes('Native notepad persistence — 日本語') || !first.notes_json.includes('smoke-file.png')) throw new Error('Meeting switch lost original notes or the selected file');
    sessionStorage.setItem('workspace_meeting_id', id);
    localStorage.setItem('meetily.lastNotesMeeting', id);
    sessionStorage.setItem('notepad-smoke-phase', 'reopen');
    location.href = '/';
  } catch (error) {
    await invoke('notepad_smoke_report', { report: { ok: false, error: String(error), native_webview: true, body: document.body.innerText.slice(0, 2000) } }).catch(() => {});
  }
})();

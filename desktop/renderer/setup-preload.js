const { contextBridge, ipcRenderer } = require('electron');
contextBridge.exposeInMainWorld('setup', {
  submit: (v) => ipcRenderer.send('setup:submit', v),
  cancel: () => ipcRenderer.send('setup:cancel'),
  onStatus: (cb) => ipcRenderer.on('setup:status', (_e, t) => cb(String(t))),
});

const { contextBridge, ipcRenderer } = require('electron')
contextBridge.exposeInMainWorld('cataly', {
  mac: process.platform === 'darwin',
  snapshot: () => ipcRenderer.invoke('snapshot'),
  send: text => ipcRenderer.invoke('send', text)
})

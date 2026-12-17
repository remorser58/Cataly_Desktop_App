const { app, BrowserWindow, ipcMain, nativeTheme } = require('electron')
const path = require('node:path')
const os = require('node:os')
const hub = require('./hub.cjs')

const mac = process.platform === 'darwin'
const acrylic = process.platform === 'win32' && Number(os.release().split('.')[2]) >= 22621
nativeTheme.themeSource = 'dark'

function openWindow() {
  const win = new BrowserWindow({
    width: 1240, height: 850, minWidth: 720, minHeight: 560,
    show: false, autoHideMenuBar: true, title: 'Cataly',
    titleBarStyle: 'hidden',
    backgroundColor: mac || acrylic ? '#00000000' : '#151519',
    ...(mac ? {
      trafficLightPosition: { x: 18, y: 19 }, vibrancy: 'sidebar', visualEffectState: 'active'
    } : {
      titleBarOverlay: { color: '#09090b', symbolColor: '#efefed', height: 46 },
      ...(acrylic && { backgroundMaterial: 'acrylic' })
    }),
    webPreferences: { preload: path.join(__dirname, 'preload.cjs'), sandbox: true, contextIsolation: true }
  })
  win.webContents.setWindowOpenHandler(() => ({ action: 'deny' }))
  win.webContents.on('will-navigate', event => event.preventDefault())
  win.once('ready-to-show', () => win.show())
  win.loadFile(path.join(__dirname, 'dist/index.html'))
}

app.whenReady().then(() => {
  ipcMain.handle('snapshot', () => hub.snapshot())
  ipcMain.handle('send', (_, text) => hub.send(text))
  openWindow()
  app.on('activate', () => { if (!BrowserWindow.getAllWindows().length) openWindow() })
})
app.on('window-all-closed', () => { if (!mac) app.quit() })

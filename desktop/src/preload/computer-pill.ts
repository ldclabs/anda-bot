import { contextBridge, ipcRenderer } from 'electron'
import type {
  ComputerPillAction,
  ComputerPillBridge,
  ComputerPillView
} from '../shared/computer'

const api: ComputerPillBridge = {
  invoke: (action: ComputerPillAction) => ipcRenderer.invoke('anda:computer-pill', action),
  onState: (listener: (state: ComputerPillView) => void) => {
    const handler = (_event: Electron.IpcRendererEvent, state: ComputerPillView) => listener(state)
    ipcRenderer.on('anda:computer-pill:state', handler)
    return () => ipcRenderer.removeListener('anda:computer-pill:state', handler)
  }
}

contextBridge.exposeInMainWorld('andaPill', api)

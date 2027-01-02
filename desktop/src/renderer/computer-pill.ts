import { mount } from 'svelte'
import type { ComputerPillBridge } from '../shared/computer'
import './computer-pill.css'
import ComputerPill from './ComputerPill.svelte'

declare global {
  interface Window {
    andaPill?: ComputerPillBridge
  }
}

mount(ComputerPill, { target: document.getElementById('app')! })

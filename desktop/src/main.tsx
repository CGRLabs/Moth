import './diagnostics'
import './bridge'
// Keeps the old read-only fixture as a fallback when window.moth could not be
// installed (it no-ops when the bridge is present).
import './moth-browser-stub'
import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { App } from './App.js'
import './styles.css'

const container = document.getElementById('root')
if (!container) throw new Error('Root container is missing from index.html')

createRoot(container).render(
  <StrictMode>
    <App />
  </StrictMode>
)

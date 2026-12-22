"use strict";

class Landing {
  constructor () {
    this.reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)')

    window.addEventListener('app:hot_reload:page_loaded', () => this.construct())
    this.construct()
  }

  construct () {
    this.labelCards()
    this.playTerminal()
  }

  /**
   * Harmonic gives every card's overlay link the same "Read more" text.
   */
  labelCards () {
    document.querySelectorAll('.cim-guides .card').forEach(card => {
      const title = card.querySelector('.header')
      if (title)
        card.querySelector('.link-overlay a')?.setAttribute('aria-label', title.textContent)
    })
  }

  /**
   * Reveal the terminal demo line by line, once per page load.
   */
  playTerminal () {
    const terminal = document.querySelector('.cim-terminal')
    if (!terminal || terminal.dataset.played || this.reducedMotion.matches)
      return

    terminal.dataset.played = 'true'
    terminal.querySelectorAll('.line').forEach((line, i) => {
      line.animate([{ opacity: 0 }, { opacity: 1 }], {
        duration: 120, delay: i * 240, fill: 'backwards'
      })
    })
  }
}

new Landing()

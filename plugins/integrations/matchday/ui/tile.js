// Source-editor tile: what Matchday does and where its page is.
(async function () {
  'use strict';

  var tuliprox = window.tuliprox;
  await tuliprox.ready;

  function render() {
    // The host passes the locale direction; keep the document in step when it changes.
    document.documentElement.setAttribute('dir', tuliprox.dir === 'rtl' ? 'rtl' : 'ltr');
    document.documentElement.setAttribute('lang', tuliprox.locale || 'en');
    document.title = tuliprox.t('tile.title');
    document.getElementById('heading').textContent = tuliprox.t('tile.title');
    document.getElementById('body').textContent = tuliprox.t('tile.description');
    document.getElementById('open').textContent = tuliprox.t('tile.open');
    tuliprox.resize();
  }

  render();
  tuliprox.on('locale', render);
  tuliprox.on('theme', function () { tuliprox.resize(); });
})();

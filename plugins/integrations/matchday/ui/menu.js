// "Matchday": the menu page. Match report, managed-channel plan, cached events, team aliases
// and stream corrections. Every string is a locale key, and every value from the API is written
// with textContent.
(async function () {
  'use strict';

  var tuliprox = window.tuliprox;
  var c = window.matchdayCommon;
  var $ = function (id) { return document.getElementById(id); };
  function t(key, params) { return tuliprox.t(key, params); }

  await tuliprox.ready;

  var TABS = ['report', 'channels', 'events', 'aliases'];
  var TAB_KEYS = {
    report: 'tab.report',
    channels: 'tab.channels',
    events: 'tab.events',
    aliases: 'tab.aliases'
  };
  var CATEGORIES = ['matched', 'failed', 'filtered', 'excluded'];
  var STATUSES = ['scheduled', 'live', 'final', 'postponed', 'cancelled'];
  var EVENT_LIMIT = 500;

  var state = {
    tab: 'report',
    report: null,
    reportError: null,
    reportLoadingMore: false,
    reportSeq: 0,
    channels: null,
    channelsError: null,
    channelsLoadingMore: false,
    channelsSeq: 0,
    events: null,
    eventsError: null,
    eventsLoadingMore: false,
    eventsSeq: 0,
    aliases: null,
    aliasesError: null,
    aliasesLoadingMore: false,
    aliasesSeq: 0,
    filter: '',
    eventLeague: '',
    correctionInput: '',
    correctionFilter: '',
    correctionStream: '',
    correctionTarget: 'ignore',
    aliasDraft: { alias: '', team_name: '', league: '' }
  };

  // ---------------------------------------------------------------------------
  // Small builders
  // ---------------------------------------------------------------------------

  function paragraph(value, className) {
    return c.el('p', { class: className || '', text: value });
  }

  function notice(value, kind) {
    return c.el('div', { class: 'notice ' + (kind || ''), role: 'status', text: value });
  }

  function table(headers, rows, caption) {
    var node = c.el('table');
    if (caption) node.appendChild(c.el('caption', { text: caption }));
    var head = c.el('thead');
    var headRow = c.el('tr');
    headers.forEach(function (header) {
      headRow.appendChild(c.el('th', { scope: 'col', text: header }));
    });
    head.appendChild(headRow);
    node.appendChild(head);
    var body = c.el('tbody');
    rows.forEach(function (cells) {
      var row = c.el('tr');
      cells.forEach(function (cell) {
        var td = c.el('td');
        if (cell && cell.nodeType) td.appendChild(cell);
        else td.textContent = cell === null || cell === undefined ? '' : String(cell);
        row.appendChild(td);
      });
      body.appendChild(row);
    });
    node.appendChild(body);
    return c.el('div', { class: 'table-wrap' }, [node]);
  }

  function bulletList(children) {
    return c.el('ul', { class: 'members' }, children);
  }

  function pill(category, label) {
    return c.el('span', { class: 'pill ' + category, text: label });
  }

  function loadMoreRow(busy, onClick) {
    var button = c.el('button', {
      type: 'button',
      text: busy ? t('paging.loading') : t('paging.load_more')
    });
    button.disabled = Boolean(busy);
    button.addEventListener('click', onClick);
    return c.el('div', { class: 'row' }, [button]);
  }

  function matchup(event) {
    var away = event.away && event.away.name ? event.away.name : '';
    var home = event.home && event.home.name ? event.home.name : '';
    if (away && home) return away + ' @ ' + home;
    return event.name || event.short_name || event.id || '';
  }

  function streamMatches(stream, needle) {
    if (!needle) return true;
    var parts = [
      stream.stream_name,
      stream.stream_key,
      stream.group,
      stream.category,
      stream.reason,
      stream.detail,
      stream.keyword,
      stream.segment,
      stream.feed_side
    ];
    if (stream.event) parts.push(stream.event.name, stream.event.league, stream.event.id);
    return parts.some(function (part) {
      return typeof part === 'string' && part.toLowerCase().indexOf(needle) >= 0;
    });
  }

  // ---------------------------------------------------------------------------
  // Loading
  // ---------------------------------------------------------------------------

  function loadReport() {
    var seq = ++state.reportSeq;
    state.reportError = null;
    state.reportLoadingMore = false;
    return tuliprox.rpc('get-match-report', {}).then(function (view) {
      if (seq !== state.reportSeq) return;
      state.report = view;
      applyCorrectionDefaults();
      renderReport();
      renderAliases();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.reportSeq) return;
      state.reportError = c.describeError(error);
      renderReport();
      renderAliases();
      tuliprox.resize();
    });
  }

  function loadMoreReport() {
    if (!state.report || state.reportLoadingMore || typeof state.report.next_offset !== 'number') return;
    var seq = state.reportSeq;
    state.reportLoadingMore = true;
    renderReport();
    return tuliprox.rpc('get-match-report', { offset: state.report.next_offset }).then(function (view) {
      if (seq !== state.reportSeq) return;
      state.reportLoadingMore = false;
      var current = state.report.inputs || [];
      (view.inputs || []).forEach(function (incoming) {
        var existing = current.filter(function (item) { return item.input === incoming.input; })[0];
        if (existing) {
          existing.streams = (existing.streams || []).concat(incoming.streams || []);
          existing.generated_at = incoming.generated_at;
          existing.counts = incoming.counts;
        } else {
          current.push(incoming);
        }
      });
      state.report.inputs = current;
      state.report.now = view.now;
      state.report.truncated = Boolean(view.truncated);
      state.report.next_offset = view.next_offset;
      applyCorrectionDefaults();
      renderReport();
      renderAliases();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.reportSeq) return;
      state.reportLoadingMore = false;
      tuliprox.toast('error', t('report.error', { error: c.describeError(error) }));
      renderReport();
      tuliprox.resize();
    });
  }

  function loadChannels() {
    var seq = ++state.channelsSeq;
    state.channelsError = null;
    state.channelsLoadingMore = false;
    return tuliprox.rpc('get-channels', {}).then(function (view) {
      if (seq !== state.channelsSeq) return;
      state.channels = view;
      renderChannels();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.channelsSeq) return;
      state.channelsError = c.describeError(error);
      renderChannels();
      tuliprox.resize();
    });
  }

  function loadMoreChannels() {
    if (!state.channels || state.channelsLoadingMore || typeof state.channels.next_offset !== 'number') return;
    var seq = state.channelsSeq;
    state.channelsLoadingMore = true;
    renderChannels();
    return tuliprox.rpc('get-channels', { offset: state.channels.next_offset }).then(function (view) {
      if (seq !== state.channelsSeq) return;
      state.channelsLoadingMore = false;
      var current = state.channels.bindings || [];
      (view.bindings || []).forEach(function (incoming) {
        var existing = current.filter(function (item) {
          return item.kind === incoming.kind && item.name === incoming.name;
        })[0];
        if (existing) {
          existing.channels = (existing.channels || []).concat(incoming.channels || []);
          existing.updated_at = incoming.updated_at;
          existing.total = incoming.total;
        } else {
          current.push(incoming);
        }
      });
      state.channels.bindings = current;
      state.channels.now = view.now;
      state.channels.truncated = Boolean(view.truncated);
      state.channels.next_offset = view.next_offset;
      renderChannels();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.channelsSeq) return;
      state.channelsLoadingMore = false;
      tuliprox.toast('error', t('channels.error', { error: c.describeError(error) }));
      renderChannels();
      tuliprox.resize();
    });
  }

  function loadEvents() {
    var seq = ++state.eventsSeq;
    state.eventsError = null;
    state.eventsLoadingMore = false;
    return tuliprox.rpc('get-events', { limit: EVENT_LIMIT }).then(function (view) {
      if (seq !== state.eventsSeq) return;
      state.events = view;
      renderEvents();
      renderAliases();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.eventsSeq) return;
      state.eventsError = c.describeError(error);
      renderEvents();
      renderAliases();
      tuliprox.resize();
    });
  }

  function loadMoreEvents() {
    if (!state.events || state.eventsLoadingMore || typeof state.events.next_offset !== 'number') return;
    var seq = state.eventsSeq;
    state.eventsLoadingMore = true;
    renderEvents();
    return tuliprox.rpc('get-events', { limit: EVENT_LIMIT, offset: state.events.next_offset }).then(function (view) {
      if (seq !== state.eventsSeq) return;
      state.eventsLoadingMore = false;
      state.events.events = (state.events.events || []).concat(view.events || []);
      state.events.truncated = Boolean(view.truncated);
      state.events.next_offset = view.next_offset;
      renderEvents();
      renderAliases();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.eventsSeq) return;
      state.eventsLoadingMore = false;
      tuliprox.toast('error', t('events.error', { error: c.describeError(error) }));
      renderEvents();
      tuliprox.resize();
    });
  }

  function loadAliases() {
    var seq = ++state.aliasesSeq;
    state.aliasesError = null;
    state.aliasesLoadingMore = false;
    return tuliprox.rpc('list-aliases', {}).then(function (view) {
      if (seq !== state.aliasesSeq) return;
      state.aliases = view;
      renderAliases();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.aliasesSeq) return;
      state.aliasesError = c.describeError(error);
      renderAliases();
      tuliprox.resize();
    });
  }

  function loadMoreAliases() {
    if (!state.aliases || state.aliasesLoadingMore || typeof state.aliases.next_offset !== 'number') return;
    var seq = state.aliasesSeq;
    state.aliasesLoadingMore = true;
    renderAliases();
    return tuliprox.rpc('list-aliases', { offset: state.aliases.next_offset }).then(function (view) {
      if (seq !== state.aliasesSeq) return;
      state.aliasesLoadingMore = false;
      state.aliases.aliases = (state.aliases.aliases || []).concat(view.aliases || []);
      state.aliases.count = view.count;
      state.aliases.truncated = Boolean(view.truncated);
      state.aliases.next_offset = view.next_offset;
      renderAliases();
      tuliprox.resize();
    }, function (error) {
      if (seq !== state.aliasesSeq) return;
      state.aliasesLoadingMore = false;
      tuliprox.toast('error', t('aliases.error', { error: c.describeError(error) }));
      renderAliases();
      tuliprox.resize();
    });
  }

  // ---------------------------------------------------------------------------
  // Tabs
  // ---------------------------------------------------------------------------

  function selectTab(name) {
    state.tab = name;
    TABS.forEach(function (tab) {
      var selected = tab === name;
      var button = $('tab-' + tab);
      button.setAttribute('aria-selected', selected ? 'true' : 'false');
      button.tabIndex = selected ? 0 : -1;
      $('panel-' + tab).hidden = !selected;
    });
    if (name === 'report' && !state.report && !state.reportError) loadReport();
    if (name === 'channels' && !state.channels && !state.channelsError) loadChannels();
    if (name === 'events' && !state.events && !state.eventsError) loadEvents();
    if (name === 'aliases') {
      if (!state.aliases && !state.aliasesError) loadAliases();
      if (!state.report && !state.reportError) loadReport();
      if (!state.events && !state.eventsError) loadEvents();
    }
    tuliprox.resize();
  }

  function onTabKey(event, name) {
    var index = TABS.indexOf(name);
    var next = null;
    if (event.key === 'ArrowRight') next = TABS[(index + 1) % TABS.length];
    else if (event.key === 'ArrowLeft') next = TABS[(index + TABS.length - 1) % TABS.length];
    else if (event.key === 'Home') next = TABS[0];
    else if (event.key === 'End') next = TABS[TABS.length - 1];
    if (!next) return;
    event.preventDefault();
    selectTab(next);
    $('tab-' + next).focus();
  }

  function initTabs() {
    var list = $('tabs');
    TABS.forEach(function (name) {
      var button = c.el('button', {
        type: 'button',
        role: 'tab',
        id: 'tab-' + name,
        'aria-controls': 'panel-' + name,
        'aria-selected': 'false'
      });
      button.tabIndex = -1;
      button.addEventListener('click', function () { selectTab(name); });
      button.addEventListener('keydown', function (event) { onTabKey(event, name); });
      list.appendChild(button);
    });
  }

  // ---------------------------------------------------------------------------
  // Static texts
  // ---------------------------------------------------------------------------

  function renderStatic() {
    // The host passes the locale direction; keep the document in step when it changes.
    document.documentElement.setAttribute('dir', tuliprox.dir === 'rtl' ? 'rtl' : 'ltr');
    document.documentElement.setAttribute('lang', tuliprox.locale || 'en');
    document.title = t('menu.title');
    $('heading').textContent = t('menu.title');
    $('tabs').setAttribute('aria-label', t('tabs.label'));
    TABS.forEach(function (name) {
      $('tab-' + name).textContent = t(TAB_KEYS[name]);
    });
    $('report-filter-label').textContent = t('report.filter');
    $('report-filter').placeholder = t('report.filter_placeholder');
    $('report-refresh').textContent = t('report.refresh');
    $('channels-refresh').textContent = t('channels.refresh');
    $('events-league-label').textContent = t('events.league');
    $('events-refresh').textContent = t('events.refresh');
    var footer = $('footer');
    if (footer) {
      c.clear(footer);
      footer.appendChild(c.text(t('footer.license') + ' · '));
      footer.appendChild(c.el('a', {
        href: 'https://github.com/euzu/tuliprox/tree/develop/plugins/integrations/matchday',
        target: '_blank',
        rel: 'noopener noreferrer',
        text: t('footer.source')
      }));
      footer.appendChild(c.text(' · '));
      footer.appendChild(c.el('a', {
        href: 'https://github.com/Pharaoh-Labs/teamarr',
        target: '_blank',
        rel: 'noopener noreferrer',
        text: t('footer.teamarr')
      }));
    }
  }

  // ---------------------------------------------------------------------------
  // Match report
  // ---------------------------------------------------------------------------

  function countsText(counts) {
    var total = Number(counts.total || 0);
    var matched = Number(counts.matched || 0);
    var failed = Number(counts.failed || 0);
    var unmatched = Math.max(0, total - matched);
    return t('report.counts', { matched: matched, unmatched: unmatched, failed: failed, total: total });
  }

  function categoryPill(category) {
    var known = CATEGORIES.indexOf(category) >= 0;
    return pill(known ? category : 'matched', known ? t('category.' + category) : String(category || ''));
  }

  function reportRow(stream) {
    var eventCell = '';
    if (stream.event) {
      eventCell = c.el('span');
      eventCell.appendChild(c.text(stream.event.name));
      eventCell.appendChild(c.text(' '));
      eventCell.appendChild(c.el('span', { class: 'muted small', text: c.formatTime(stream.event.start_unix) }));
    }
    var reason = stream.reason || '';
    if (stream.detail) reason = reason ? reason + ': ' + stream.detail : stream.detail;
    var confidence = typeof stream.confidence === 'number' ? Math.round(stream.confidence * 100) + '%' : '';
    return [
      stream.stream_name || stream.stream_key,
      stream.group,
      categoryPill(stream.category),
      eventCell,
      reason,
      confidence
    ];
  }

  function renderReport() {
    var body = $('report-body');
    c.clear(body);
    $('report-updated').textContent = '';
    if (state.reportError) {
      body.appendChild(notice(t('report.error', { error: state.reportError }), 'warn'));
      return;
    }
    if (!state.report) {
      body.appendChild(paragraph(t('report.loading'), 'muted'));
      return;
    }
    var report = state.report;
    var inputs = report.inputs || [];
    if (report.truncated) body.appendChild(notice(t('report.truncated'), 'warn'));
    if (inputs.length === 0) {
      body.appendChild(paragraph(t('report.no_inputs'), 'muted'));
      return;
    }
    var generated = 0;
    inputs.forEach(function (input) {
      if (input.generated_at > generated) generated = input.generated_at;
    });
    $('report-updated').textContent = generated
      ? t('report.updated', { time: c.formatTime(generated) })
      : t('report.never');

    var needle = state.filter.trim().toLowerCase();
    inputs.forEach(function (input) {
      var streams = input.streams || [];
      var rows = streams.filter(function (stream) { return streamMatches(stream, needle); });
      var section = c.el('section', { class: 'group' });
      var heading = c.el('h2');
      heading.appendChild(c.text(input.input));
      heading.appendChild(c.text(' '));
      heading.appendChild(c.el('span', { class: 'muted counts', text: countsText(input.counts || {}) }));
      section.appendChild(heading);
      if (streams.length === 0) {
        section.appendChild(paragraph(t('report.empty'), 'muted'));
      } else if (rows.length === 0) {
        section.appendChild(paragraph(t('report.no_match'), 'muted'));
      } else {
        section.appendChild(table([
          t('report.col.stream'),
          t('report.col.group'),
          t('report.col.category'),
          t('report.col.event'),
          t('report.col.reason'),
          t('report.col.confidence')
        ], rows.map(reportRow), null));
      }
      body.appendChild(section);
    });
    if (report.truncated && typeof report.next_offset === 'number') {
      body.appendChild(loadMoreRow(state.reportLoadingMore, loadMoreReport));
    }
  }

  // ---------------------------------------------------------------------------
  // Channel plan
  // ---------------------------------------------------------------------------

  function bindingLabel(binding) {
    var kind = binding.kind === 'input' ? t('binding.input')
      : binding.kind === 'target' ? t('binding.target')
        : String(binding.kind || '');
    return kind + ': ' + binding.name;
  }

  function channelRow(channel) {
    var nameCell = c.el('div');
    nameCell.appendChild(c.el('span', { text: channel.name || channel.id }));
    var details = [channel.group, channel.segment, channel.keyword].filter(Boolean);
    if (details.length) nameCell.appendChild(c.el('div', { class: 'muted small', text: details.join(' · ') }));

    var members = (channel.members || []).map(function (member) {
      var name = member.name || member.stream_key;
      return c.el('li', { text: member.input ? t('channels.member', { name: name, input: member.input }) : name });
    });
    var memberCell = members.length ? bulletList(members) : c.el('span', { class: 'muted', text: t('channels.no_members') });

    return [
      channel.number === null || channel.number === undefined ? '–' : channel.number,
      nameCell,
      channel.event_id || '',
      channel.create_at_unix ? c.formatTime(channel.create_at_unix) : '–',
      channel.delete_at_unix ? c.formatTime(channel.delete_at_unix) : '–',
      memberCell
    ];
  }

  function renderChannels() {
    var body = $('channels-body');
    c.clear(body);
    if (state.channelsError) {
      body.appendChild(notice(t('channels.error', { error: state.channelsError }), 'warn'));
      return;
    }
    if (!state.channels) {
      body.appendChild(paragraph(t('channels.loading'), 'muted'));
      return;
    }
    if (state.channels.truncated) {
      body.appendChild(notice(t('channels.truncated'), 'warn'));
    }
    var bindings = state.channels.bindings || [];
    if (bindings.length === 0) {
      body.appendChild(paragraph(t('channels.empty'), 'muted'));
      if (state.channels.truncated && typeof state.channels.next_offset === 'number') {
        body.appendChild(loadMoreRow(state.channelsLoadingMore, loadMoreChannels));
      }
      return;
    }
    bindings.forEach(function (binding) {
      var section = c.el('section', { class: 'group' });
      var heading = c.el('h2');
      heading.appendChild(c.text(bindingLabel(binding)));
      if (binding.updated_at) {
        heading.appendChild(c.text(' '));
        heading.appendChild(c.el('span', {
          class: 'muted counts',
          text: t('channels.updated', { time: c.formatTime(binding.updated_at) })
        }));
      }
      section.appendChild(heading);
      var channels = binding.channels || [];
      if (channels.length === 0) {
        section.appendChild(paragraph(t('channels.empty_binding'), 'muted'));
      } else {
        section.appendChild(table([
          t('channels.col.number'),
          t('channels.col.name'),
          t('channels.col.event'),
          t('channels.col.start'),
          t('channels.col.delete'),
          t('channels.col.members')
        ], channels.map(channelRow), null));
      }
      body.appendChild(section);
    });
    if (state.channels.truncated && typeof state.channels.next_offset === 'number') {
      body.appendChild(loadMoreRow(state.channelsLoadingMore, loadMoreChannels));
    }
  }

  // ---------------------------------------------------------------------------
  // Cached events
  // ---------------------------------------------------------------------------

  function statusPill(status) {
    var known = STATUSES.indexOf(status) >= 0;
    return pill(known ? status : 'scheduled', known ? t('status.' + status) : String(status || ''));
  }

  function eventRow(event) {
    var venue = event.venue && event.venue.name ? event.venue.name : '';
    var broadcasts = (event.broadcasts || []).map(function (broadcast) { return broadcast.name; }).filter(Boolean);
    return [
      c.formatTime(event.start_unix, state.events ? state.events.timezone : ''),
      event.name || matchup(event),
      statusPill(event.status && event.status.state ? event.status.state : 'scheduled'),
      venue,
      broadcasts.join(', ')
    ];
  }

  function renderEventLeagues(leagues, names) {
    var select = $('events-league');
    c.clear(select);
    select.appendChild(c.el('option', { value: '', text: t('events.all_leagues') }));
    leagues.forEach(function (code) {
      select.appendChild(c.el('option', { value: code, text: names[code] || code }));
    });
    if (leagues.indexOf(state.eventLeague) < 0) state.eventLeague = '';
    select.value = state.eventLeague;
  }

  function renderEvents() {
    var body = $('events-body');
    c.clear(body);
    var select = $('events-league');
    c.clear(select);
    select.appendChild(c.el('option', { value: '', text: t('events.all_leagues') }));
    $('events-range').textContent = '';
    if (state.eventsError) {
      body.appendChild(notice(t('events.error', { error: state.eventsError }), 'warn'));
      return;
    }
    if (!state.events) {
      body.appendChild(paragraph(t('events.loading'), 'muted'));
      return;
    }
    var view = state.events;
    var events = view.events || [];
    $('events-range').textContent = view.from && view.to
      ? t('events.range', { from: view.from, to: view.to, timezone: view.timezone || '' })
      : '';

    var names = {};
    events.forEach(function (event) {
      if (event.league && event.league_name) names[event.league] = event.league_name;
    });
    var leagues = (view.leagues || []).slice();
    events.forEach(function (event) {
      if (event.league && leagues.indexOf(event.league) < 0) leagues.push(event.league);
    });
    renderEventLeagues(leagues, names);

    if (view.truncated) body.appendChild(notice(t('events.truncated'), 'warn'));
    if (view.missing_days && view.missing_days.length) {
      body.appendChild(notice(t('events.missing', { days: view.missing_days.join(', ') }), ''));
    }

    var shown = events.filter(function (event) {
      return !state.eventLeague || event.league === state.eventLeague;
    });
    if (shown.length === 0) {
      body.appendChild(paragraph(t('events.empty'), 'muted'));
      if (view.truncated && typeof view.next_offset === 'number') {
        body.appendChild(loadMoreRow(state.eventsLoadingMore, loadMoreEvents));
      }
      return;
    }
    var order = [];
    var groups = {};
    shown.forEach(function (event) {
      var key = event.league || '';
      if (!groups[key]) {
        groups[key] = [];
        order.push(key);
      }
      groups[key].push(event);
    });
    order.forEach(function (key) {
      var section = c.el('section', { class: 'group' });
      section.appendChild(c.el('h2', { text: names[key] || key }));
      section.appendChild(table([
        t('events.col.start'),
        t('events.col.match'),
        t('events.col.status'),
        t('events.col.venue'),
        t('events.col.broadcast')
      ], groups[key].map(eventRow), null));
      body.appendChild(section);
    });
    if (view.truncated && typeof view.next_offset === 'number') {
      body.appendChild(loadMoreRow(state.eventsLoadingMore, loadMoreEvents));
    }
  }

  // ---------------------------------------------------------------------------
  // Aliases and corrections
  // ---------------------------------------------------------------------------

  function textField(id, labelKey, draft, key, required) {
    var wrap = c.el('div', { class: 'field' });
    wrap.appendChild(c.el('label', { for: id, text: t(labelKey) }));
    var input = c.el('input', { id: id, type: 'text', autocomplete: 'off' });
    input.value = draft[key] || '';
    input.required = Boolean(required);
    input.addEventListener('input', function () { draft[key] = input.value; });
    wrap.appendChild(input);
    return wrap;
  }

  function aliasForm() {
    var form = c.el('form', { class: 'form-row' });
    form.appendChild(textField('alias-alias', 'aliases.alias', state.aliasDraft, 'alias', true));
    form.appendChild(textField('alias-team', 'aliases.team', state.aliasDraft, 'team_name', true));
    form.appendChild(textField('alias-league', 'aliases.league', state.aliasDraft, 'league', false));
    form.appendChild(c.el('div', { class: 'field field-action' }, [
      c.el('button', { type: 'submit', class: 'primary', text: t('aliases.add') })
    ]));
    form.addEventListener('submit', function (event) {
      event.preventDefault();
      saveAlias();
    });
    return form;
  }

  function saveAlias() {
    var alias = state.aliasDraft.alias.trim();
    var team = state.aliasDraft.team_name.trim();
    if (!alias || !team) {
      tuliprox.toast('warning', t('aliases.invalid'));
      return;
    }
    tuliprox.rpc('set-alias', {
      alias: alias,
      team_name: team,
      league: state.aliasDraft.league.trim()
    }).then(function () {
      state.aliasDraft = { alias: '', team_name: '', league: '' };
      tuliprox.toast('success', t('aliases.saved'));
      loadAliases();
    }, function (error) {
      tuliprox.toast('error', t('aliases.save_error', { error: c.describeError(error) }));
    });
  }

  function deleteAlias(alias) {
    tuliprox.rpc('delete-alias', { alias: alias }).then(function () {
      tuliprox.toast('success', t('aliases.deleted'));
      loadAliases();
    }, function (error) {
      tuliprox.toast('error', t('aliases.delete_error', { error: c.describeError(error) }));
    });
  }

  function renderAliasList(body) {
    var aliases = state.aliases.aliases || [];
    if (state.aliases.truncated) {
      body.appendChild(notice(t('aliases.truncated'), 'warn'));
    }
    if (aliases.length === 0) {
      body.appendChild(paragraph(t('aliases.empty'), 'muted'));
      if (state.aliases.truncated && typeof state.aliases.next_offset === 'number') {
        body.appendChild(loadMoreRow(state.aliasesLoadingMore, loadMoreAliases));
      }
      return;
    }
    body.appendChild(paragraph(t('aliases.count', { count: state.aliases.count || aliases.length }), 'muted small'));
    var rows = aliases.map(function (entry) {
      var remove = c.el('button', { type: 'button', class: 'danger', text: t('aliases.delete') });
      remove.addEventListener('click', function () { deleteAlias(entry.alias); });
      return [entry.alias, entry.team_name, entry.league || '', remove];
    });
    body.appendChild(table([
      t('aliases.alias'),
      t('aliases.team'),
      t('aliases.league'),
      t('aliases.action')
    ], rows, null));
    if (state.aliases.truncated && typeof state.aliases.next_offset === 'number') {
      body.appendChild(loadMoreRow(state.aliasesLoadingMore, loadMoreAliases));
    }
  }

  function selectedInputStreams() {
    if (!state.report || !state.report.inputs) return [];
    var input = state.report.inputs.filter(function (entry) {
      return entry.input === state.correctionInput;
    })[0];
    return input && input.streams ? input.streams : [];
  }

  function applyCorrectionDefaults() {
    var inputs = state.report && state.report.inputs ? state.report.inputs : [];
    var names = inputs.map(function (entry) { return entry.input; });
    if (names.indexOf(state.correctionInput) < 0) state.correctionInput = names.length ? names[0] : '';
    var keys = selectedInputStreams().map(function (stream) { return stream.stream_key; });
    if (keys.indexOf(state.correctionStream) < 0) state.correctionStream = '';
  }

  function streamOptionText(stream) {
    var name = stream.stream_name || stream.stream_key;
    if (stream.event) return name + ' — ' + stream.event.name;
    if (stream.reason) return name + ' — ' + stream.reason;
    return name;
  }

  function pinCorrection() {
    var key = state.correctionStream;
    if (!key) {
      tuliprox.toast('warning', t('corrections.no_stream'));
      return;
    }
    tuliprox.rpc('set-correction', {
      input: state.correctionInput,
      stream_key: key,
      event_id: state.correctionTarget || 'ignore'
    }).then(function () {
      tuliprox.toast('success', t('corrections.saved'));
      loadReport();
    }, function (error) {
      tuliprox.toast('error', t('corrections.save_error', { error: c.describeError(error) }));
    });
  }

  function removeCorrection() {
    var key = state.correctionStream;
    if (!key) {
      tuliprox.toast('warning', t('corrections.no_stream'));
      return;
    }
    tuliprox.rpc('delete-correction', { input: state.correctionInput, stream_key: key }).then(function () {
      tuliprox.toast('success', t('corrections.removed'));
      loadReport();
    }, function (error) {
      tuliprox.toast('error', t('corrections.remove_error', { error: c.describeError(error) }));
    });
  }

  function renderCorrections(body) {
    if (state.reportError) {
      body.appendChild(notice(t('report.error', { error: state.reportError }), 'warn'));
      return;
    }
    if (!state.report) {
      body.appendChild(paragraph(t('corrections.loading'), 'muted'));
      return;
    }
    var inputs = state.report.inputs || [];
    if (inputs.length === 0) {
      body.appendChild(paragraph(t('corrections.empty'), 'muted'));
      return;
    }
    applyCorrectionDefaults();

    var form = c.el('form', { class: 'corrections' });

    var inputWrap = c.el('div', { class: 'field' });
    inputWrap.appendChild(c.el('label', { for: 'correction-input', text: t('corrections.input') }));
    var inputSelect = c.el('select', { id: 'correction-input' });
    inputs.forEach(function (entry) {
      inputSelect.appendChild(c.el('option', { value: entry.input, text: entry.input }));
    });
    inputSelect.value = state.correctionInput;
    inputSelect.addEventListener('change', function () {
      state.correctionInput = inputSelect.value;
      state.correctionStream = '';
      renderAliases();
      tuliprox.resize();
    });
    inputWrap.appendChild(inputSelect);
    form.appendChild(inputWrap);

    var filterWrap = c.el('div', { class: 'field' });
    filterWrap.appendChild(c.el('label', { for: 'correction-filter', text: t('corrections.filter') }));
    var filterInput = c.el('input', {
      id: 'correction-filter',
      type: 'search',
      autocomplete: 'off',
      placeholder: t('report.filter_placeholder')
    });
    filterInput.value = state.correctionFilter;
    filterWrap.appendChild(filterInput);
    form.appendChild(filterWrap);

    var streamWrap = c.el('div', { class: 'field field-wide' });
    streamWrap.appendChild(c.el('label', { for: 'correction-stream', text: t('corrections.stream') }));
    var streamSelect = c.el('select', { id: 'correction-stream', size: '6' });
    streamWrap.appendChild(streamSelect);
    form.appendChild(streamWrap);

    var targetWrap = c.el('div', { class: 'field' });
    targetWrap.appendChild(c.el('label', { for: 'correction-target', text: t('corrections.target') }));
    var targetSelect = c.el('select', { id: 'correction-target' });
    targetSelect.appendChild(c.el('option', { value: 'ignore', text: t('corrections.ignore') }));
    var events = state.events && state.events.events ? state.events.events : [];
    events.forEach(function (event) {
      if (!event.id) return;
      var league = event.league_name || event.league || '';
      targetSelect.appendChild(c.el('option', {
        value: event.id,
        text: league + ' · ' + (event.name || matchup(event)) + ' · ' + c.formatTime(event.start_unix, state.events.timezone)
      }));
    });
    var targets = Array.prototype.map.call(targetSelect.options, function (option) { return option.value; });
    if (targets.indexOf(state.correctionTarget) < 0) state.correctionTarget = 'ignore';
    targetSelect.value = state.correctionTarget;
    targetSelect.addEventListener('change', function () { state.correctionTarget = targetSelect.value; });
    targetWrap.appendChild(targetSelect);
    form.appendChild(targetWrap);

    var save = c.el('button', { type: 'submit', class: 'primary', text: t('corrections.pin') });
    var clearButton = c.el('button', { type: 'button', text: t('corrections.clear') });
    clearButton.addEventListener('click', function () { removeCorrection(); });
    form.appendChild(c.el('div', { class: 'field field-action' }, [save, clearButton]));

    function rebuildStreams() {
      var chosen = state.correctionStream;
      var needle = state.correctionFilter.trim().toLowerCase();
      var streams = selectedInputStreams().filter(function (stream) {
        return streamMatches(stream, needle);
      });
      c.clear(streamSelect);
      streamSelect.appendChild(c.el('option', { value: '', text: t('corrections.choose_stream') }));
      streams.forEach(function (stream) {
        streamSelect.appendChild(c.el('option', {
          value: stream.stream_key,
          text: streamOptionText(stream)
        }));
      });
      var present = streams.some(function (stream) { return stream.stream_key === chosen; });
      state.correctionStream = present ? chosen : '';
      streamSelect.value = state.correctionStream;
    }

    rebuildStreams();
    filterInput.addEventListener('input', function () {
      state.correctionFilter = filterInput.value;
      rebuildStreams();
      tuliprox.resize();
    });
    streamSelect.addEventListener('change', function () { state.correctionStream = streamSelect.value; });
    form.addEventListener('submit', function (event) {
      event.preventDefault();
      pinCorrection();
    });

    body.appendChild(form);
    if (state.eventsError) {
      body.appendChild(notice(t('events.error', { error: state.eventsError }), 'warn'));
    }
  }

  function renderAliases() {
    var body = $('aliases-body');
    c.clear(body);

    body.appendChild(c.el('h2', { text: t('aliases.heading') }));
    body.appendChild(paragraph(t('aliases.hint'), 'muted'));
    body.appendChild(aliasForm());
    if (state.aliasesError) body.appendChild(notice(t('aliases.error', { error: state.aliasesError }), 'warn'));
    else if (!state.aliases) body.appendChild(paragraph(t('aliases.loading'), 'muted'));
    else renderAliasList(body);

    body.appendChild(c.el('h2', { text: t('corrections.heading') }));
    body.appendChild(paragraph(t('corrections.hint'), 'muted'));
    renderCorrections(body);
  }

  // ---------------------------------------------------------------------------
  // Boot
  // ---------------------------------------------------------------------------

  function renderAll() {
    renderStatic();
    renderReport();
    renderChannels();
    renderEvents();
    renderAliases();
    tuliprox.resize();
  }

  $('report-filter').addEventListener('input', function () {
    state.filter = $('report-filter').value;
    renderReport();
    tuliprox.resize();
  });
  $('report-refresh').addEventListener('click', function () { loadReport(); });
  $('channels-refresh').addEventListener('click', function () { loadChannels(); });
  $('events-refresh').addEventListener('click', function () { loadEvents(); });
  $('events-league').addEventListener('change', function () {
    state.eventLeague = $('events-league').value;
    renderEvents();
    tuliprox.resize();
  });

  initTabs();
  renderStatic();
  renderAll();
  selectTab('report');

  tuliprox.on('locale', renderAll);
  tuliprox.on('theme', function () { tuliprox.resize(); });
})();

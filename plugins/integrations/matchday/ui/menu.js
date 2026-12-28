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
    return c.el('tp-table', {}, [node]);
  }

  function bulletList(children) {
    return c.el('ul', { class: 'members' }, children);
  }

  function pill(category, label) {
    return c.el('span', { class: 'pill ' + category, text: label });
  }

  function loadMoreRow(busy, onClick) {
    var button = document.createElement('tp-button');
    button.setAttribute('label', busy ? t('paging.loading') : t('paging.load_more'));
    button.disabled = Boolean(busy);
    button.addEventListener('click', onClick);
    return c.el('div', { class: 'row' }, [button]);
  }

  // Sets a tp-select list only when it changed, so a rebuild does not close
  // an open list or drop the focus. The value is kept in step too.
  function setSelectOptions(select, options, value) {
    var key = JSON.stringify(options);
    var changed = select._tpOptionsKey !== key;
    if (changed) {
      select._tpOptionsKey = key;
      select.options = options;
    }
    // A choice that is gone from the list reads as '', so a new list always gets its value.
    if (changed || select.value !== value) select.value = value;
  }

  // A render rebuilds its body. When the focus sits inside, put it back on
  // the control at the same place (same host index, same caret in a field).
  function captureFocus(body) {
    var active = document.activeElement;
    if (!active || !body.contains(active)) return null;
    var host = active.closest ? active.closest('tp-button, tp-icon-button, tp-input, tp-select, tp-checkbox') : null;
    var hosts = Array.prototype.slice.call(body.querySelectorAll('tp-button, tp-icon-button, tp-input, tp-select, tp-checkbox'));
    var caret = typeof active.selectionStart === 'number' ? active.selectionStart : null;
    return {
      hostId: host && host.id ? host.id : null,
      index: host ? hosts.indexOf(host) : -1,
      count: hosts.length,
      caret: caret,
    };
  }

  function restoreFocus(body, saved) {
    if (!saved) return;
    var hosts = Array.prototype.slice.call(body.querySelectorAll('tp-button, tp-icon-button, tp-input, tp-select, tp-checkbox'));
    var target = null;
    if (saved.hostId) {
      var byId = document.getElementById(saved.hostId);
      if (byId && body.contains(byId)) target = byId;
    }
    // Without an id, only trust the place when nothing was added or removed,
    // so the focus cannot land on a different control.
    if (!target && !saved.hostId && saved.index >= 0 && hosts.length === saved.count) target = hosts[saved.index];
    if (!target) return;
    var active = document.activeElement;
    if (active && active !== body && body.contains(active)) return;
    if (typeof target.focus === 'function') target.focus();
    var inner = target.querySelector ? target.querySelector('input') : null;
    if (saved.caret !== null && inner && typeof inner.setSelectionRange === 'function') {
      try { inner.setSelectionRange(saved.caret, saved.caret); } catch (ignored) { /* field type without a caret */ }
    }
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

  // The kit tabs own the keyboard and the panels; this only loads the data
  // of a tab the first time it shows.
  function onTab(name) {
    state.tab = name;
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

  // ---------------------------------------------------------------------------
  // Static texts
  // ---------------------------------------------------------------------------

  function renderStatic() {
    document.title = t('menu.title');
    var tablist = $('tabs').querySelector('[role="tablist"]');
    if (tablist) tablist.setAttribute('aria-label', t('tabs.label'));
    TABS.forEach(function (name) { $('panel-' + name).setAttribute('data-label', t(TAB_KEYS[name])); });
    $('report-filter').setAttribute('label', t('report.filter'));
    $('report-filter').setAttribute('placeholder', t('report.filter_placeholder'));
    $('report-refresh').setAttribute('label', t('report.refresh'));
    $('channels-refresh').setAttribute('label', t('channels.refresh'));
    $('events-league').setAttribute('label', t('events.league'));
    $('events-refresh').setAttribute('label', t('events.refresh'));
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
    var saved = captureFocus(body);
    renderReportBody();
    restoreFocus(body, saved);
  }

  function renderReportBody() {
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
    var saved = captureFocus(body);
    renderChannelsBody();
    restoreFocus(body, saved);
  }

  function renderChannelsBody() {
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
    if (leagues.indexOf(state.eventLeague) < 0) state.eventLeague = '';
    var options = [{ value: '', label: t('events.all_leagues') }];
    leagues.forEach(function (code) {
      options.push({ value: code, label: names[code] || code });
    });
    setSelectOptions($('events-league'), options, state.eventLeague);
  }

  function renderEvents() {
    var body = $('events-body');
    var saved = captureFocus(body);
    renderEventsBody();
    restoreFocus(body, saved);
  }

  function renderEventsBody() {
    var body = $('events-body');
    c.clear(body);
    $('events-range').textContent = '';
    if (state.eventsError) {
      setSelectOptions($('events-league'), [{ value: '', label: t('events.all_leagues') }], '');
      body.appendChild(notice(t('events.error', { error: state.eventsError }), 'warn'));
      return;
    }
    if (!state.events) {
      setSelectOptions($('events-league'), [{ value: '', label: t('events.all_leagues') }], '');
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
    var input = document.createElement('tp-input');
    input.id = id;
    input.setAttribute('type', 'text');
    input.setAttribute('label', t(labelKey));
    if (required) input.setAttribute('required', '');
    input.value = draft[key] || '';
    input.addEventListener('input', function () { draft[key] = input.value; });
    wrap.appendChild(input);
    return wrap;
  }

  // The sandbox of the frame blocks form submits, so the button checks the form and runs.
  function runForm(form, button, run) {
    function go() { if (form.reportValidity()) run(); }
    button.addEventListener('click', go);
    form.addEventListener('keydown', function (event) {
      if (event.key !== 'Enter' || event.isComposing || event.target.nodeName !== 'INPUT') return;
      event.preventDefault();
      if (event.target.type !== 'search') go();
    });
  }

  function aliasForm() {
    var form = c.el('form', { class: 'form-row' });
    form.appendChild(textField('alias-alias', 'aliases.alias', state.aliasDraft, 'alias', true));
    form.appendChild(textField('alias-team', 'aliases.team', state.aliasDraft, 'team_name', true));
    form.appendChild(textField('alias-league', 'aliases.league', state.aliasDraft, 'league', false));
    var add = document.createElement('tp-button');
    add.id = 'alias-add';
    add.setAttribute('variant', 'primary');
    add.setAttribute('label', t('aliases.add'));
    form.appendChild(c.el('div', { class: 'field field-action' }, [add]));
    runForm(form, add, saveAlias);
    return form;
  }

  function saveAlias() {
    var sent = JSON.stringify(state.aliasDraft);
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
      // What was typed while the save ran stays.
      if (JSON.stringify(state.aliasDraft) === sent) state.aliasDraft = { alias: '', team_name: '', league: '' };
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
      var remove = document.createElement('tp-icon-button');
      remove.id = 'alias-delete-' + entry.alias;
      remove.setAttribute('icon', 'Delete');
      remove.setAttribute('label', t('aliases.delete'));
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

    var inputSelect = document.createElement('tp-select');
    inputSelect.id = 'correction-input';
    inputSelect.setAttribute('label', t('corrections.input'));
    setSelectOptions(inputSelect, inputs.map(function (entry) {
      return { value: entry.input, label: entry.input };
    }), state.correctionInput);
    inputSelect.addEventListener('change', function () {
      state.correctionInput = inputSelect.value;
      state.correctionStream = '';
      renderAliases();
      tuliprox.resize();
    });
    form.appendChild(c.el('div', { class: 'field' }, [inputSelect]));

    var filterInput = document.createElement('tp-input');
    filterInput.id = 'correction-filter';
    filterInput.setAttribute('type', 'search');
    filterInput.setAttribute('label', t('corrections.filter'));
    filterInput.setAttribute('placeholder', t('report.filter_placeholder'));
    filterInput.value = state.correctionFilter;
    form.appendChild(c.el('div', { class: 'field' }, [filterInput]));

    var streamSelect = document.createElement('tp-select');
    streamSelect.id = 'correction-stream';
    streamSelect.setAttribute('label', t('corrections.stream'));
    form.appendChild(c.el('div', { class: 'field field-wide' }, [streamSelect]));

    var targetOptions = [{ value: 'ignore', label: t('corrections.ignore') }];
    var events = state.events && state.events.events ? state.events.events : [];
    events.forEach(function (event) {
      if (!event.id) return;
      var league = event.league_name || event.league || '';
      targetOptions.push({
        value: event.id,
        label: league + ' · ' + (event.name || matchup(event)) + ' · ' + c.formatTime(event.start_unix, state.events.timezone)
      });
    });
    if (!targetOptions.some(function (option) { return option.value === state.correctionTarget; })) {
      state.correctionTarget = 'ignore';
    }
    var targetSelect = document.createElement('tp-select');
    targetSelect.id = 'correction-target';
    targetSelect.setAttribute('label', t('corrections.target'));
    setSelectOptions(targetSelect, targetOptions, state.correctionTarget);
    targetSelect.addEventListener('change', function () { state.correctionTarget = targetSelect.value; });
    form.appendChild(c.el('div', { class: 'field' }, [targetSelect]));

    var save = document.createElement('tp-button');
    save.id = 'correction-pin';
    save.setAttribute('variant', 'primary');
    save.setAttribute('label', t('corrections.pin'));
    var clearButton = document.createElement('tp-button');
    clearButton.id = 'correction-clear';
    clearButton.setAttribute('label', t('corrections.clear'));
    clearButton.addEventListener('click', function () { removeCorrection(); });
    form.appendChild(c.el('div', { class: 'field field-action' }, [save, clearButton]));

    function rebuildStreams() {
      var chosen = state.correctionStream;
      var needle = state.correctionFilter.trim().toLowerCase();
      var streams = selectedInputStreams().filter(function (stream) {
        return streamMatches(stream, needle);
      });
      var present = streams.some(function (stream) { return stream.stream_key === chosen; });
      state.correctionStream = present ? chosen : '';
      var options = [{ value: '', label: t('corrections.choose_stream') }];
      streams.forEach(function (stream) {
        options.push({ value: stream.stream_key, label: streamOptionText(stream) });
      });
      setSelectOptions(streamSelect, options, state.correctionStream);
    }

    rebuildStreams();
    filterInput.addEventListener('input', function () {
      state.correctionFilter = filterInput.value;
      rebuildStreams();
      tuliprox.resize();
    });
    streamSelect.addEventListener('change', function () { state.correctionStream = streamSelect.value; });
    runForm(form, save, pinCorrection);

    body.appendChild(form);
    if (state.eventsError) {
      body.appendChild(notice(t('events.error', { error: state.eventsError }), 'warn'));
    }
  }

  function renderAliases() {
    var body = $('aliases-body');
    var saved = captureFocus(body);
    renderAliasesBody(body);
    restoreFocus(body, saved);
  }

  function renderAliasesBody(body) {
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

  $('tabs').addEventListener('tabchange', function (event) { onTab(event.detail.id); });

  renderStatic();
  renderAll();
  onTab('report');

  tuliprox.on('locale', renderAll);
  tuliprox.on('theme', function () { tuliprox.resize(); });
})();

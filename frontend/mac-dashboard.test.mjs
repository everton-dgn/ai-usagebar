import assert from 'node:assert/strict';
import React from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { createServer } from 'vite';

process.env.TZ = 'UTC';
const server = await createServer({ server: { middlewareMode: true, hmr: false, ws: false }, appType: 'custom' });

try {
  const { MacDashboard, MacPanelHeader } = await server.ssrLoadModule('/src/screens/MacDashboard.tsx');
  const { ProviderSection } = await server.ssrLoadModule('/src/components/ProviderSection.tsx');
  const { ProviderDetail } = await server.ssrLoadModule('/src/screens/ProviderDetail.tsx');
  const { Settings } = await server.ssrLoadModule('/src/screens/Settings.tsx');
  const { TooltipProvider } = await server.ssrLoadModule('/src/components/ui/tooltip.tsx');
  const { LanguageProvider, translateUsage } = await server.ssrLoadModule('/src/lib/i18n.tsx');
  assert.equal(translateUsage('pt-BR', '0% elapsed · on track'), '0% do período transcorrido · dentro do ritmo');
  assert.equal(translateUsage('en', '0% elapsed · on track'), '0% elapsed · on track');
  const { accountSwitchFor, emptyLayout, emptyPayload, layoutForProviderView, parseHostPayload, projectCards, providerLinks } = await server.ssrLoadModule('/src/model.js');
  const nowMs = Date.parse('2026-09-24T11:00:00Z');
  const card = {
    id: 'anthropic', title: 'Claude', plan: '', stale: false, error: '', rows: [{
      kind: 'metric', key: 'session', label: 'Session', headline: 'percent',
      usedPercent: 46, leftPercent: 54, resetAt: '2026-09-24T12:00:00Z',
      reset: '', detail: '', severity: 'low', value: '46%', window: 18_000,
    }],
  };
  const payload = {
    entries: [{ id: 'anthropic', shortName: 'cld', status: 'ready' }],
    primary: 'anthropic', generatedAt: nowMs, nextRefreshAt: nowMs + 60_000,
    hostError: '', version: 'test',
  };

  const focused = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [{ ...card, rows: [...card.rows, { kind: 'block', label: 'Credits', body: ['balance: 0'] }] }, { ...card, id: 'zai', title: 'Z.AI' }],
      layout: { ...emptyLayout(), rows: { anthropic: { always: ['metric:session'], demand: ['block:Credits'], off: { 'block:Credits': true, 'link:Status': true, 'link:Dashboard': true } } } },
      nowMs, payload, focusId: 'anthropic', onOpenCustomize() {},
    })));
  assert.doesNotMatch(focused, /mac-provider-tabs|balance: 0|Z\.AI|mac-provider-refresh/);
  assert.match(focused, /Claude/);
  // A missing focused account must never fall back to the overview's primary.
  const missingFocused = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [card], layout: emptyLayout(), nowMs, payload,
      focusId: 'openai@removed', onOpenCustomize() {},
    })));
  assert.doesNotMatch(missingFocused, /mac-provider-tabs|mac-provider-card|Claude|46%/);
  const identity = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [{ ...card, id: 'openai@work', title: 'Codex' }],
      layout: { ...emptyLayout(), showPlan: false }, nowMs,
      payload: { ...payload, entries: [{ id: 'openai@work', email: 'work@example.test', status: 'ready' }] },
      focusId: 'openai@work', onOpenCustomize() {},
    })));
  assert.match(identity, /work@example\.test/);
  assert.doesNotMatch(identity, /E-mail indisponível/);
  assert.match(focused, /E-mail indisponível nesta conexão/);
  for (const id of ['zai', 'minimax', 'kimi', 'cursor', 'copilot', 'kiro', 'antigravity', 'nous']) {
    const markup = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
      React.createElement(MacDashboard, {
        cards: [{ ...card, id, title: id }], layout: emptyLayout(), nowMs,
        payload: { ...payload, entries: [{ id, email: 'account@example.test', status: 'ready' }] },
        focusId: id, onOpenCustomize() {},
      })));
    assert.match(markup, /account@example\.test/, `${id} renders identity from its own entry`);
    assert.doesNotMatch(markup, /work@example\.test|E-mail indisponível/);
  }
  assert.doesNotMatch(identity, /Uso atual/);
  for (const pinned of [false, true]) {
    const header = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
      React.createElement(MacPanelHeader, { cards: [card], focusId: 'anthropic', pinned, onPin() {}, onOpenSettings() {} })));
    assert.equal((header.match(/<button/g) || []).length, 4);
    assert.doesNotMatch(header, /AI Usage|mac-view-switch/);
    assert.match(header, /mac-pin-button/);
    assert.match(header, new RegExp(`aria-label="${pinned ? 'Fechar o painel ao clicar fora' : 'Manter o painel aberto'}" aria-pressed="${pinned}"`));
    assert.match(header, /aria-label="Redefinir tamanho do painel"/);
  }
  const overviewHeader = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacPanelHeader, { cards: [card], view: 'list', pinned: true, onView() {}, onPin() {}, onOpenSettings() {} })));
  assert.match(overviewHeader, /AI Usage/);
  assert.match(overviewHeader, /aria-label="Lista" aria-pressed="true"/);
  assert.match(overviewHeader, /aria-label="Abas" aria-pressed="false"/);
  assert.match(overviewHeader, /aria-label="Fechar o painel ao clicar fora" aria-pressed="true"/);
  assert.doesNotMatch(overviewHeader, /aria-label="Redefinir tamanho do painel"/);
  assert.equal((overviewHeader.match(/<button/g) || []).length, 5);

  const hiddenLinks = { always: ['metric:session'], demand: [], off: { 'link:Status': true, 'link:Dashboard': true } };
  for (const View of [MacDashboard, ProviderSection]) {
    const html = renderToStaticMarkup(React.createElement(TooltipProvider, {},
      React.createElement(LanguageProvider, { language: 'pt-BR' },
        React.createElement(View, {
          card, cards: [card], layout: { ...emptyLayout(), rows: { anthropic: hiddenLinks }, showAs: 'used' },
          payload, nowMs, onOpenCustomize() {},
        }))));
    assert.ok(!/status\.anthropic|>Status<|>Dashboard</.test(html), 'both views respect hidden links');
    assert.match(html, /46% usados/, 'both views respect usage display preference');
  }
  const collapsed = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [{ ...card, rows: [...card.rows, { kind: 'block', label: 'Credits', body: ['extra details'] }] }],
      layout: { ...emptyLayout(), collapsed: { anthropic: true } }, nowMs, payload, focusId: 'anthropic',
      onOpenCustomize() {}, onToggleCollapse() {},
    })));
  assert.ok(!collapsed.includes('extra details'), 'on-demand rows stay collapsed');
  assert.match(collapsed, /aria-expanded="false"/);

  // The same provider can be compact in the overview and detailed in its own
  // dropdown. Its editor must show which mode owns each switch.
  const modeCard = { ...card, rows: [...card.rows, { kind: 'text', label: 'Details', value: 'individual detail' }] };
  const separate = {
    ...emptyLayout(),
    collapsed: { anthropic: true },
    rows: { anthropic: { always: ['session'], demand: ['text:Details'], off: { 'text:Details': true, 'link:Status': true, 'link:Dashboard': true } } },
    individual: {
      collapsed: {}, hideExtras: false,
      rows: { anthropic: { always: ['text:Details', 'session'], demand: [], off: { 'link:Status': true } } },
    },
  };
  function renderView(View, props) {
    return renderToStaticMarkup(React.createElement(TooltipProvider, {},
      React.createElement(LanguageProvider, { language: 'pt-BR' }, React.createElement(View, props))));
  }
  const compactList = renderView(ProviderSection, { card: modeCard, payload, nowMs, layout: layoutForProviderView(separate, 'overview') });
  assert.doesNotMatch(compactList, /individual detail|>Painel</);
  const detailedDropdown = renderView(MacDashboard, {
    cards: [modeCard], payload, nowMs, focusId: card.id,
    layout: layoutForProviderView(separate, 'individual'), onOpenCustomize() {}, onToggleCollapse() {},
  });
  assert.match(detailedDropdown, /individual detail/);
  assert.match(detailedDropdown, />Painel</);
  assert.ok(detailedDropdown.indexOf('individual detail') < detailedDropdown.indexOf('mac-metric-heading'), 'independent row order reaches the dropdown');
  for (const view of ['overview', 'individual']) {
    const settings = renderView(ProviderDetail, {
      card: modeCard, layout: layoutForProviderView(separate, view), view,
      onView() {}, onToggleCollapse() {}, onReorderRows() {}, onToggleRow() {}, onToggleStar() {},
    });
    assert.match(settings, new RegExp(`id="provider-view-${view}"[^>]*aria-selected="true"`));
    assert.match(settings, /Lista completa/);
    assert.match(settings, /Individual/);
    assert.match(settings, /role="tabpanel"/);
    function checked(label) {
      const button = (settings.match(/<button[^>]*>/g) || []).find((tag) => tag.includes(`aria-label="${label}"`));
      assert.ok(button, label);
      return button.match(/aria-checked="([^"]+)"/)?.[1];
    }
    assert.equal(checked('Mostrar detalhes ao abrir'), String(view === 'individual'));
    assert.equal(checked('Mostrar Painel'), String(view === 'individual'));
  }

  // MiniMax exposes the same configurable links in both modes. Their visibility
  // follows each mode's saved choice, including account-qualified provider ids.
  const minimaxCard = { ...card, id: 'minimax@work', title: 'MiniMax' };
  assert.deepEqual(providerLinks(minimaxCard.id), [
    { label: 'Dashboard', url: 'https://platform.minimax.io/user-center/payment/token-plan' },
    { label: 'API Keys', url: 'https://platform.minimax.io/user-center/basic-information/interface-key' },
  ]);
  const minimaxLayout = {
    ...emptyLayout(),
    rows: { [minimaxCard.id]: { always: ['session'], demand: [], off: { 'link:Dashboard': true, 'link:API Keys': true } } },
    individual: { rows: { [minimaxCard.id]: { always: ['session'], demand: [], off: { 'link:API Keys': true } } }, collapsed: {}, hideExtras: false },
  };
  for (const view of ['overview', 'individual']) {
    const layout = layoutForProviderView(minimaxLayout, view);
    const editor = renderView(ProviderDetail, {
      card: minimaxCard, layout, view,
      onView() {}, onReorderRows() {}, onToggleRow() {}, onToggleStar() {},
    });
    assert.match(editor, /aria-label="Mostrar Painel"/, 'MiniMax offers the dashboard preference');
    assert.match(editor, /aria-label="Mostrar Chaves de API"/, 'MiniMax offers the API keys preference');
    const dashboard = renderView(MacDashboard, {
      cards: [minimaxCard], layout, payload, nowMs, focusId: view === 'individual' ? minimaxCard.id : '',
      onOpenCustomize() {},
    });
    assert.equal(dashboard.includes('>Painel<'), view === 'individual');
    assert.doesNotMatch(dashboard, />Chaves de API</);
  }

  function note(resetTimes) {
    const html = renderToStaticMarkup(
      React.createElement(LanguageProvider, { language: 'pt-BR' },
        React.createElement(MacDashboard, {
          cards: [card], layout: { resetTimes, timeFormat: '24' }, nowMs, payload,
          onOpenCustomize() {}, onOpenSettings() {},
        })),
    );
    return html.match(/<div class="mac-metric-note"><span>([^<]+)<\/span>/)?.[1];
  }

  assert.equal(note('exact'), 'Redefine hoje às 12:00');
  // Tabs name the provider in full and draw its icon: never a short code or initials.
  const named = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [{ ...card, id: 'anthropic@principal', title: 'Claude · principal' }], layout: emptyLayout(), nowMs,
      payload: { ...payload, entries: [{ id: 'anthropic@principal', shortName: 'cld', status: 'ready' }], primary: 'anthropic@principal' },
      onOpenCustomize() {},
    })));
  assert.match(named, /<span class="mac-tab-name">Claude · principal<\/span>/);
  assert.doesNotMatch(named, />cld</);
  assert.doesNotMatch(named, />CL</);
  assert.equal(note('countdown'), 'Redefine em 1h 0m');
  const withGoal = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [card], layout: { ...emptyLayout(), usageGoal: true }, nowMs, payload,
      onOpenCustomize() {}, onOpenSettings() {},
    })));
  assert.match(withGoal, /Meta agora<\/span><strong>80%<\/strong>/);
  assert.match(withGoal, /class="mac-goal-meter" role="progressbar"/);
  assert.doesNotMatch(renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [card], layout: emptyLayout(), nowMs, payload,
      onOpenCustomize() {}, onOpenSettings() {},
    }))), /mac-goal-meter/);
  const settingsPayload = { ...emptyPayload(''), os: 'macos' };
  const settingsProps = {
    cards: [card], layout: emptyLayout(), nowMs, payload: settingsPayload,
    resetArmed: false,
    onAlwaysShowPace() {}, onUsageGoal() {}, onLanguage() {}, onOpenCustomize() {},
    onOpenProvider() {}, onReorderProviders() {}, onToggleProvider() {},
    onResetCustomization() {}, onResetTimes() {}, onShowAs() {},
    onTheme() {}, onTimeFormat() {}, onPanelView() {}, onShowPlan() {}, onColorThresholds() {}, onTabChange() {},
  };
  function settingsTab(tab) {
    return renderToStaticMarkup(React.createElement(TooltipProvider, {},
      React.createElement(LanguageProvider, { language: 'pt-BR' },
        React.createElement(Settings, { ...settingsProps, tab }))));
  }
  const general = settingsTab('general');
  const panelViewTab = ['general', 'preferences'].map(settingsTab).find((html) => /Visualização do painel/.test(html));
  assert.ok(panelViewTab, 'the Panel View picker is on a macOS settings tab');
  assert.match(general, /role="tablist"/);
  assert.match(general, /Iniciar ao entrar/);
  assert.doesNotMatch(general, /Alertas de limite/);
  assert.doesNotMatch(general, /Redefinir toda a personalização/);
  const providers = settingsTab('providers');
  assert.match(providers, /Redefinir toda a personalização/);
  assert.match(providers, /Claude/);
  assert.doesNotMatch(providers, /Iniciar ao entrar/);
  const alerts = settingsTab('alerts');
  assert.match(alerts, /Alertas de limite/);
  assert.doesNotMatch(alerts, /Iniciar ao entrar/);
  const menu = settingsTab('menu');
  assert.match(menu, /Barra de menus/);
  assert.doesNotMatch(menu, /Exibição do uso/);
  const preferences = settingsTab('preferences');
  assert.match(preferences, /Aparência/);
  assert.match(preferences, /Exibição do uso/);
  assert.match(preferences, /Meta de uso/);
  assert.doesNotMatch(preferences, /Barra de menus/);
  // Both views color the bar by what is used, with the thresholds from the layout.
  const at = (used) => ({ ...card, rows: [{ ...card.rows[0], usedPercent: used, leftPercent: 100 - used, value: `${used}%` }] });
  const tabsColor = (used, colorThresholds) => renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [at(used)], layout: { ...emptyLayout(), colorThresholds }, nowMs, payload,
      onOpenCustomize() {}, onOpenSettings() {},
    }))).match(/class="mac-meter-fill" data-color="(\w+)"/)?.[1];
  const listColor = (used, colorThresholds) => renderToStaticMarkup(React.createElement(TooltipProvider, {},
    React.createElement(LanguageProvider, { language: 'pt-BR' },
      React.createElement(ProviderSection, { card: at(used), layout: { ...emptyLayout(), colorThresholds }, nowMs })))).match(/class="meter-fill" data-color="(\w+)"/)?.[1];
  // The number beside each bar takes the same color.
  const tabsNumber = (used) => renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [at(used)], layout: emptyLayout(), nowMs, payload,
      onOpenCustomize() {}, onOpenSettings() {},
    }))).match(/<strong data-usage="(\w+)">\d+%[^<]*<\/strong>/)?.[1];
  const listNumber = (used) => renderToStaticMarkup(React.createElement(TooltipProvider, {},
    React.createElement(LanguageProvider, { language: 'pt-BR' },
      React.createElement(ProviderSection, { card: at(used), layout: emptyLayout(), nowMs })))).match(/class="plain-btn[^"]*" data-usage="(\w+)"/)?.[1];
  for (const number of [tabsNumber, listNumber]) {
    assert.equal(number(46), 'green');
    assert.equal(number(75), 'yellow');
    assert.equal(number(90), 'red');
  }
  for (const color of [tabsColor, listColor]) {
    assert.equal(color(46, { yellow: 70, red: 85 }), 'green');
    assert.equal(color(75, { yellow: 70, red: 85 }), 'yellow');
    assert.equal(color(90, { yellow: 70, red: 85 }), 'red');
    assert.equal(color(75, { yellow: 80, red: 95 }), 'green');
  }
  // The threshold inputs carry the red-above-yellow rule as their bounds.
  const colors = renderToStaticMarkup(React.createElement(TooltipProvider, {},
    React.createElement(LanguageProvider, { language: 'pt-BR' },
      React.createElement(Settings, { ...settingsProps, layout: { ...emptyLayout(), colorThresholds: { yellow: 60, red: 80 } }, tab: 'preferences' }))));
  assert.match(colors, /min="1" max="79"[^>]*aria-label="Amarelo a partir de"/);
  assert.match(colors, /min="61" max="100"[^>]*aria-label="Vermelho a partir de"/);
  // The tabs view's card carries the account star: outline to switch, filled on the account in use.
  const accountsPayload = {
    ...payload,
    entries: [{ id: 'anthropic@work', shortName: 'cld', status: 'ready' }, { id: 'anthropic@home', shortName: 'cld', status: 'ready' }],
    primary: 'anthropic@work',
    accounts: { anthropic: { active: 'home', labels: ['work', 'home'], switching: false, error: '', target: '' } },
  };
  const tabsAccount = (selected) => renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, {
      cards: [{ ...card, id: 'anthropic@work', title: 'Claude' }, { ...card, id: 'anthropic@home', title: 'Claude · 2' }],
      layout: emptyLayout(), nowMs, payload: accountsPayload, focusId: selected,
      onOpenCustomize() {}, onSwitchAccount() {},
    })));
  assert.match(tabsAccount('anthropic@work'), /aria-label="Use Claude \(switches Claude Code and the VS Code extension\)"/);
  assert.match(tabsAccount('anthropic@home'), /aria-label="Claude · 2 is the active account"/);
  // A failed switch spells its reason out inside the card. Before, the star only turned red and
  // the reason lived in its tooltip, so these match element text, never the aria-label/title copy.
  const missingLogin = 'Esta conta está sem uma sessão salva, e conectar contas ainda não está disponível na interface.';
  const failedAccounts = parseHostPayload({
    accounts: {
      anthropic: {
        active: 'work', labels: ['work', 'conta2', 'home'], target: 'conta2', switching: false,
        error: `${missingLogin}\u0007‮\n<b>x</b>`,
      },
    },
  }).accounts;
  const shownReason = `${missingLogin} &lt;b&gt;x&lt;/b&gt;`;
  const failureNote = (html) => html.match(/<p[^>]*data-switch-failure=""[^>]*>[\s\S]*?<\/p>/)?.[0] ?? '';
  const failedPayload = {
    ...payload,
    entries: ['work', 'conta2', 'home'].map((label) => ({ id: `anthropic@${label}`, shortName: 'cld', status: 'ready' })),
    primary: 'anthropic@work',
    accounts: failedAccounts,
  };
  const listFor = (id, accounts = failedAccounts) => renderToStaticMarkup(React.createElement(TooltipProvider, {},
    React.createElement(LanguageProvider, { language: 'pt-BR' },
      React.createElement(ProviderSection, {
        account: accountSwitchFor(id, accounts), card: { ...card, id, title: 'Claude · 2' },
        layout: emptyLayout(), nowMs, onSwitchAccount() {},
      }))));
  for (const html of [
    listFor('anthropic@conta2'),
    renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
      React.createElement(MacDashboard, {
        cards: [{ ...card, id: 'anthropic@conta2', title: 'Claude · 2' }],
        layout: emptyLayout(), nowMs, payload: failedPayload, focusId: 'anthropic@conta2',
        onOpenCustomize() {}, onSwitchAccount() {},
      }))),
  ]) {
    const note = failureNote(html);
    assert.match(note, /role="alert"/);
    assert.ok(note.includes(`>Não foi possível trocar para esta conta: ${shownReason}</span>`), note || html);
    // Control, bidi and line-break characters never reach the card; markup stays text.
    assert.doesNotMatch(note, /[\u0000-\u001f\u007f‪-‮⁦-⁩]|<b>/);
    // The note names no command, terminal or button.
    assert.doesNotMatch(note, /<button|terminal|`/i);
  }
  // Only the failed target says so: not the account in use, another login, or a running switch.
  assert.equal(failureNote(listFor('anthropic@work')), '');
  assert.equal(failureNote(listFor('anthropic@home')), '');
  const running = { anthropic: { ...failedAccounts.anthropic, switching: true } };
  assert.equal(failureNote(listFor('anthropic@conta2', running)), '');
  assert.equal(failureNote(listFor('anthropic@conta2', { anthropic: { ...failedAccounts.anthropic, error: '' } })), '');
  // The card's error row shows the hint projectCards chose from the host's
  // sign_in; it used to re-explain the error from the card id alone, which
  // dropped every provider hint for the generic sentence.
  const [kiroCard] = projectCards(parseHostPayload({
    entries: [{
      id: 'kiro', display_name: 'Kiro', status: 'error', error: 'HTTP 401: authentication rejected', sections: [],
      sign_in: 'Needs a saved Kiro CLI sign-in. Signing in is not available in this app.',
    }],
  }), nowMs);
  const kiroHtml = renderToStaticMarkup(React.createElement(TooltipProvider, {},
    React.createElement(LanguageProvider, { language: 'en' },
      React.createElement(ProviderSection, { card: kiroCard, layout: emptyLayout(), nowMs, payload }))));
  assert.match(kiroHtml, /Sign-in expired/);
  assert.match(kiroHtml, /Needs a saved Kiro CLI sign-in\. Signing in is not available in this app\./);
  assert.doesNotMatch(kiroHtml, /This app needs a saved provider session/);
  // A cached reading whose refresh failed says so under the meters; before,
  // the popover dropped the card's warning and showed the bare HTTP footer.
  const [frozenCard] = projectCards(parseHostPayload({
    entries: [{
      id: 'anthropic', display_name: 'Claude', stale: true, sections: [
        { type: 'metric', label: 'Session', percent: 0, severity: 'low' },
        { type: 'text', label: 'HTTP 400', value: 'Refresh token expired' },
      ],
    }],
  }), nowMs);
  const frozen = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, { cards: [frozenCard], layout: emptyLayout(), nowMs, payload, focusId: 'anthropic', onOpenCustomize() {} })));
  assert.match(frozen, /Em cache/);
  assert.match(frozen, /class="mac-cached-note" title="Refresh token expired">Sessão expirada: /);
  assert.doesNotMatch(frozen, /HTTP 400/);
  assert.doesNotMatch(frozen, /sign-in-again/);

  // A session that ended has its way back on the card, and only there.
  const signInCard = (entry, sign_ins) => projectCards(parseHostPayload({
    entries: [{ id: 'anthropic@work', display_name: 'Work', sign_in_needed: true, ...entry }], sign_ins,
  }), nowMs)[0];
  const ended = { stale: true, sections: [
    { type: 'metric', label: 'Session', percent: 40, severity: 'low' },
    { type: 'text', label: 'HTTP 400', value: 'Refresh token expired' },
  ] };
  const failed = { status: 'error', error: 'HTTP 401: authentication rejected', sections: [] };
  const waiting = { 'anthropic@work': { waiting: true, error: '' } };
  const gaveUp = { 'anthropic@work': { waiting: false, error: 'The sign-in took too long.' } };
  // A provider's own panel has the button in its header, not under the meters.
  const ownPanel = (shown, focusId = shown.id) => React.createElement(React.Fragment, {},
    React.createElement(MacPanelHeader, { cards: [card, shown], focusId, onPin() {}, onOpenSettings() {} }),
    React.createElement(MacDashboard, { cards: [card, shown], layout: emptyLayout(), nowMs, payload, focusId, onOpenCustomize() {} }));
  const views = (shown) => [
    ownPanel(shown),
    React.createElement(MacDashboard, { cards: [shown], layout: emptyLayout(), nowMs, payload, onOpenCustomize() {} }),
    React.createElement(TooltipProvider, {}, React.createElement(ProviderSection, { card: shown, layout: emptyLayout(), nowMs, payload })),
  ].map((view) => renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' }, view)));
  for (const entry of [ended, failed]) {
    for (const html of views(signInCard(entry))) {
      assert.equal(html.match(/<button[^>]*>Entrar de novo<\/button>/g)?.length, 1);
      assert.match(html, /Sessão expirada/);
      assert.match(html, /Entre de novo para atualizar esta conta\./);
      assert.doesNotMatch(html, /role="(status|alert)"/);
    }
    for (const html of views(signInCard(entry, waiting))) {
      assert.match(html, /<p role="status">Termine o login no navegador\./);
      assert.equal(html.match(/<button[^>]*>Entrar de novo<\/button>/g)?.length, 1);
    }
    for (const html of views(signInCard(entry, gaveUp))) {
      assert.match(html, /<p role="alert">O login demorou demais\.<\/p>/);
      assert.equal(html.match(/<button[^>]*>Entrar de novo<\/button>/g)?.length, 1);
    }
    for (const html of views(signInCard({ ...entry, sign_in_needed: false }, waiting))) {
      assert.doesNotMatch(html, /sign-in-again|mac-header-sign-in/);
    }
    // The host would not find an account by an id that was cut.
    assert.equal(signInCard({ ...entry, id: `anthropic@${'w'.repeat(200)}` }).signIn, null);
    for (const signIns of [undefined, waiting, gaveUp]) {
      const shown = signInCard(entry, signIns);
      const [own] = views(shown);
      const button = own.search(/<button[^>]*mac-header-sign-in/);
      assert.ok(button >= 0 && button < own.indexOf('mac-pin-button'));
      assert.equal(own.includes('sign-in-again'), !!signIns, 'the card only says how the sign-in goes');
      const other = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' }, ownPanel(shown, card.id)));
      assert.doesNotMatch(other, /Entrar de novo|sign-in-again/, 'another account has the button');
    }
  }
  // The saved session of another account, and a sign-in that ended in one, say which.
  const other = 'other@example.test';
  const strayed = { status: 'error', error: 'the Claude Code login saved for this account belongs to another account', sections: [] };
  for (const html of views(signInCard({ ...strayed, signed_in_as: other }))) {
    assert.match(html, /A sessão salva é de outra conta<\/(strong|span)><span[^>]*>Login feito com other@example\.test<\/span>/);
  }
  const refused = { 'anthropic@work': { waiting: false, error: "That was another account. Try again in this one's Chrome profile." } };
  const refusedAs = { 'anthropic@work': { ...refused['anthropic@work'], signed_in_as: other } };
  for (const html of views(signInCard(failed, refusedAs))) {
    assert.match(html, /<p role="alert">O login foi de outra conta\.[^<]*<span[^>]*>Login feito com other@example\.test<\/span><\/p>/);
  }
  for (const html of [...views(signInCard(strayed)), ...views(signInCard(failed, refused))]) {
    assert.doesNotMatch(html, /Login feito com/, 'nobody is named without an address');
  }
  const fresh = renderToStaticMarkup(React.createElement(LanguageProvider, { language: 'pt-BR' },
    React.createElement(MacDashboard, { cards: [card], layout: emptyLayout(), nowMs, payload, focusId: 'anthropic', onOpenCustomize() {} })));
  assert.doesNotMatch(fresh, /mac-cached-note/);
  console.log('macOS dashboard reset display: ok');
} finally {
  await server.close();
}

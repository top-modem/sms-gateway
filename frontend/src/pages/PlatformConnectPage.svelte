<script>
  import { onMount } from 'svelte';
  import Icon from '@iconify/svelte';
  import { apiClient } from '../js/api.js';
  import { t } from '../js/i18n.js';

  let { onBack = () => {} } = $props();

  // ── State ──────────────────────────────────────────────────────────────────
  let platforms = $state([]);
  let keyDrafts = $state({});
  let keyVisible = $state({});
  let deviceDrafts = $state({});
  let platformBusy = $state('');
  let platformMsg = $state({});
  let simPlatforms = $state({});
  let uploadTargets = $state(new Set());
  const enabledPlatforms = $derived(platforms.filter(p => p.enabled));
  const targetPlatforms = $derived(enabledPlatforms.filter(p => uploadTargets.has(p.id) && p.api_key));

  let countries = $state([]);
  let selectedCountry = $state('');
  let countryFilter = $state('');

  const sortedCountries = $derived(
    [...countries].sort((a, b) => (a.name ?? '').localeCompare(b.name ?? '')),
  );

  const filteredCountries = $derived(
    countryFilter
      ? sortedCountries.filter(c =>
          c.prefix?.toLowerCase().includes(countryFilter.toLowerCase()) ||
          c.name?.toLowerCase().includes(countryFilter.toLowerCase()) ||
          c.id?.toLowerCase().includes(countryFilter.toLowerCase())
        )
      : sortedCountries,
  );

  $effect(() => {
    if (countryFilter && selectedCountry && filteredCountries.length > 0) {
      if (!filteredCountries.some(c => c.id === selectedCountry)) {
        selectedCountry = filteredCountries[0].id;
      }
    }
  });

  let sims = $state([]);
  let simCards = $state([]);
  let selected = $state(new Set());
  let loading = $state(true);
  let error = $state('');

  let uploading = $state(false);
  let uploadResult = $state(null);
  let uploadError = $state('');

  let deleting = $state(false);
  let deleteResult = $state('');
  let deleteError = $state('');

  let autoUpload = $state(true);
  let autoError = $state('');

  async function saveAutoUpload() {
    autoError = '';
    try {
      await apiClient.setWorldcodeAutoUpload(autoUpload, selectedCountry);
    } catch (e) {
      autoError = e?.data?.error ?? e?.message ?? $t('err_upload_failed');
    }
  }

  // Prefer a country default inferred from SIM MCC (e.g. UK MCC 234/235 -> +44).
  const mccToDialPrefix = {
    '234': '+44',
    '235': '+44',
    '460': '+86',
    '461': '+86',
    '454': '+852',
    '455': '+853',
    '262': '+49',
    '208': '+33',
    '222': '+39',
    '214': '+34',
    '310': '+1',
    '311': '+1',
    '312': '+1',
    '313': '+1',
    '314': '+1',
    '315': '+1',
    '316': '+1',
  };

  function normalizePrefix(prefix) {
    return String(prefix ?? '').replace(/\s+/g, '');
  }

  function matchCountryByDialPrefix(targetPrefix, list) {
    if (!targetPrefix) return null;
    const normalizedTarget = normalizePrefix(targetPrefix);
    return list.find(c => {
      const p = normalizePrefix(c.prefix);
      return p === normalizedTarget || p.startsWith(`${normalizedTarget}/`) || p.startsWith(`${normalizedTarget},`);
    }) ?? null;
  }

  function findCountryBySimMcc(simList, countryList) {
    for (const sim of simList) {
      const imsi = String(sim?.card?.imsi ?? '').trim();
      if (imsi.length < 3) continue;
      const mcc = imsi.slice(0, 3);
      const dialPrefix = mccToDialPrefix[mcc];
      if (!dialPrefix) continue;

      const matched = matchCountryByDialPrefix(dialPrefix, countryList);
      if (matched?.id) return matched.id;
    }
    return '';
  }

  const allowedNetworkStatuses = new Set(['1', '5']);

  function getNetworkStatusCode(sim) {
    return String(sim?.network_registration?.status ?? '').trim();
  }

  function canUploadToPlatform(sim) {
    return !!sim.card?.phone_number && allowedNetworkStatuses.has(getNetworkStatusCode(sim));
  }

  function getNetworkStatusLabel(sim) {
    switch (getNetworkStatusCode(sim)) {
      case '1':
        return $t('net_reg_home');
      case '2':
        return $t('net_searching');
      case '3':
        return $t('net_reg_denied');
      case '5':
        return $t('net_reg_roaming');
      case '0':
        return $t('net_not_registered');
      case '4':
        return $t('net_unknown');
      default:
        return $t('unknown');
    }
  }

  // ── Data fetching ──────────────────────────────────────────────────────────
  async function fetchData() {
    loading = true;
    error = '';
    try {
      const [platformsRes, countriesRes, infoRes, cardsRes, autoRes] = await Promise.all([
        apiClient.getPlatforms(),
        apiClient.getFirefoxCountries(),
        apiClient.getAllSimsInfo(),
        apiClient.getAllSimCards(),
        apiClient.getWorldcodeAutoUpload(),
      ]);
      const platformData = platformsRes?.data ?? platformsRes ?? {};
      // Users want RedLine listed first on this page.
      platforms = [...(platformData.platforms ?? [])].sort((a, b) => (b.id === 'redline') - (a.id === 'redline'));
      simPlatforms = platformData.sim_platforms ?? {};
      keyDrafts = Object.fromEntries(platforms.map(p => [p.id, p.api_key ?? '']));
      deviceDrafts = Object.fromEntries(platforms.map(p => [p.id, p.device_id ?? '']));
      uploadTargets = new Set(platforms.filter(p => p.enabled).map(p => p.id));
      const auto = autoRes?.data ?? autoRes ?? {};
      autoUpload = auto.enabled !== false;
      if (!selectedCountry && auto.country_id) selectedCountry = auto.country_id;
      countries = Array.isArray(countriesRes?.data) ? countriesRes.data : [];
      const infos = Array.isArray(infoRes) ? infoRes : (infoRes?.data ?? []);
      const cards = Array.isArray(cardsRes) ? cardsRes : (cardsRes?.data ?? []);
      simCards = cards;

      // Merge info and cards, keep only real SIMs
      const cardMap = Object.fromEntries(cards.map(c => [c.id, c]));
      sims = infos
        .filter(info => info.has_sim !== false && info.sim_id)
        .map(info => ({
          ...info,
          card: cardMap[info.sim_id] ?? {},
        }))
        .sort((a, b) => (a.com_port ?? '').localeCompare(b.com_port ?? '', undefined, { numeric: true }));

      // Default country selection if any SIM already has one
      if (!selectedCountry) {
        const firstWithCountry = sims.find(s => s.card?.country_code);
        if (firstWithCountry) {
          selectedCountry = firstWithCountry.card.country_code;
        } else {
          const mccDefaultCountry = findCountryBySimMcc(sims, countries);
          if (mccDefaultCountry) {
            selectedCountry = mccDefaultCountry;
          } else if (countries.length > 0) {
            selectedCountry = countries[0].id;
          }
        }
      }
    } catch (e) {
      error = e?.data?.error ?? e?.message ?? $t('err_load_platform');
    } finally {
      loading = false;
    }
  }

  onMount(fetchData);

  // ── Selection ──────────────────────────────────────────────────────────────
  function toggleSim(simId) {
    const sim = sims.find(item => item.sim_id === simId);
    if (!sim || !canUploadToPlatform(sim)) return;
    const next = new Set(selected);
    next.has(simId) ? next.delete(simId) : next.add(simId);
    selected = next;
  }

  function toggleAll() {
    if (selected.size === selectableCount) {
      selected = new Set();
    } else {
      selected = new Set(sims.filter(canUploadToPlatform).map(s => s.sim_id));
    }
  }

  // ── Helpers ────────────────────────────────────────────────────────────────
  const selectableCount = $derived(sims.filter(canUploadToPlatform).length);

  function countryName(code) {
    return countries.find(c => c.id === code)?.name ?? code;
  }

  function setPlatformMsg(id, ok, text) {
    platformMsg = { ...platformMsg, [id]: { ok, text } };
  }

  async function savePlatformKey(id) {
    const key = (keyDrafts[id] ?? '').trim();
    platformBusy = id;
    try {
      await apiClient.setPlatformKey(id, key);
      platforms = platforms.map(p => (p.id === id ? { ...p, api_key: key } : p));
      setPlatformMsg(id, true, $t('msg_key_saved'));
      return true;
    } catch (e) {
      setPlatformMsg(id, false, e?.data?.error ?? e?.message ?? $t('err_key_save_failed'));
      return false;
    } finally {
      platformBusy = '';
    }
  }

  async function testPlatformKey(id) {
    const saved = platforms.find(p => p.id === id)?.api_key ?? '';
    if ((keyDrafts[id] ?? '').trim() !== saved && !(await savePlatformKey(id))) return;
    platformBusy = id;
    try {
      await apiClient.testPlatformKey(id);
      setPlatformMsg(id, true, $t('platform_test_ok'));
    } catch (e) {
      setPlatformMsg(id, false, e?.data?.error ?? e?.message ?? $t('err_test_key'));
    } finally {
      platformBusy = '';
    }
  }

  function platformName(id) {
    return platforms.find(p => p.id === id)?.name ?? id;
  }

  function toggleUploadTarget(id) {
    const next = new Set(uploadTargets);
    next.has(id) ? next.delete(id) : next.add(id);
    uploadTargets = next;
  }

  async function setPlatformEnabled(platform, input) {
    const on = input.checked;
    if (!on && !confirm($t('platform_disable_confirm', { name: platform.name }))) {
      input.checked = true;
      return;
    }
    platformBusy = platform.id;
    try {
      await apiClient.setPlatformEnabled(platform.id, on, true);
      setPlatformMsg(platform.id, true, $t(on ? 'platform_enabled_msg' : 'platform_disabled_msg', { name: platform.name }));
      await fetchData();
    } catch (e) {
      setPlatformMsg(platform.id, false, e?.data?.error ?? e?.message ?? $t('err_switch_platform'));
      input.checked = !on;
    } finally {
      platformBusy = '';
    }
  }

  async function saveDeviceId(id) {
    platformBusy = id;
    try {
      const deviceId = (deviceDrafts[id] ?? '').trim();
      await apiClient.setPlatformDeviceId(id, deviceId);
      const saved = deviceId || (platforms.find(p => p.id === id)?.default_device_id ?? '');
      platforms = platforms.map(p => (p.id === id ? { ...p, device_id: saved } : p));
      deviceDrafts = { ...deviceDrafts, [id]: saved };
      setPlatformMsg(id, true, $t('msg_device_id_saved'));
    } catch (e) {
      setPlatformMsg(id, false, e?.data?.error ?? e?.message ?? $t('err_key_save_failed'));
    } finally {
      platformBusy = '';
    }
  }

  async function handleDelete() {
    deleteResult = '';
    deleteError = '';
    if (targetPlatforms.length === 0) {
      deleteError = $t('err_no_platform_selected');
      return;
    }
    if (!confirm($t('delete_platform_confirm', { names: targetPlatforms.map(p => p.name).join('、') }))) return;

    deleting = true;
    try {
      await apiClient.deleteAllFromPlatform(targetPlatforms.map(p => p.id));
      deleteResult = $t('msg_delete_success');
      selected = new Set();
      await fetchData();
    } catch (e) {
      deleteError = e?.data?.error ?? e?.message ?? $t('err_delete_failed');
    } finally {
      deleting = false;
    }
  }

  async function handleUpload() {
    uploadResult = null;
    uploadError = '';

    const selectedSims = sims.filter(sim => selected.has(sim.sim_id));
    const eligibleSimIds = selectedSims.filter(canUploadToPlatform).map(sim => sim.sim_id);

    if (selected.size === 0) {
      uploadError = $t('err_no_sims_selected');
      return;
    }
    if (eligibleSimIds.length !== selectedSims.length || eligibleSimIds.length === 0) {
      uploadError = $t('err_platform_requires_registered_network');
      return;
    }
    if (!selectedCountry) {
      uploadError = $t('err_no_country_selected');
      return;
    }
    if (targetPlatforms.length === 0) {
      uploadError = $t('err_no_platform_selected');
      return;
    }

    uploading = true;
    try {
      const response = await apiClient.uploadToFirefox(
        eligibleSimIds,
        selectedCountry,
        targetPlatforms.map(p => p.id),
      );
      uploadResult = response.data ?? response;
      await fetchData(); // refresh country_code persistence
    } catch (e) {
      uploadError = e?.data?.error ?? e?.message ?? $t('err_upload_failed');
    } finally {
      uploading = false;
    }
  }
</script>

<div class="flex flex-col h-dvh w-screen bg-gray-50 dark:bg-zinc-950 font-sans">
  <!-- Header -->
  <header class="flex items-center gap-3 px-4 py-3 border-b border-gray-200 dark:border-zinc-800 bg-white dark:bg-zinc-900 shadow-sm shrink-0">
    <button
      onclick={onBack}
      class="inline-flex items-center gap-1.5 h-9 px-2.5 rounded-full bg-blue-600 text-white
             shadow-sm shadow-blue-600/30 hover:bg-blue-700 transition"
      aria-label="Back"
    >
      <Icon icon="carbon:arrow-left" class="w-4 h-4" />
      <span class="text-xs font-semibold">{$t('btn_back')}</span>
    </button>
    <div class="flex items-center gap-2">
      <Icon icon="carbon:cloud-upload" class="w-5 h-5 text-gray-500 dark:text-gray-400" />
      <h1 class="text-base font-semibold text-gray-800 dark:text-gray-100">{$t('platform_connect_title')}</h1>
    </div>
  </header>

  <!-- Content -->
  <div class="flex-1 overflow-auto p-4 sm:p-8">
    {#if loading}
      <div class="max-w-3xl mx-auto space-y-4">
        <div class="bg-white dark:bg-zinc-900 rounded-xl border border-gray-200 dark:border-zinc-800 p-6 animate-pulse h-32"></div>
        <div class="bg-white dark:bg-zinc-900 rounded-xl border border-gray-200 dark:border-zinc-800 p-6 animate-pulse h-64"></div>
      </div>
    {:else if error}
      <div class="max-w-md mx-auto text-center">
        <Icon icon="carbon:warning" class="w-10 h-10 text-red-400 mx-auto mb-2" />
        <p class="text-red-500 font-medium">{error}</p>
        <button onclick={fetchData} class="mt-4 px-4 py-2 rounded-lg border border-gray-200 dark:border-zinc-700 text-sm">{$t('try_again')}</button>
      </div>
    {:else}
      <div class="max-w-4xl mx-auto space-y-6">
        <!-- Platforms card -->
        <div class="bg-white dark:bg-zinc-900 rounded-xl border border-gray-200 dark:border-zinc-800 shadow-sm p-6">
          <h2 class="text-sm font-semibold text-gray-800 dark:text-gray-100 mb-1">{$t('platform_select_title')}</h2>
          <p class="text-xs text-gray-500 dark:text-gray-400 mb-4">{$t('platform_select_desc')}</p>

          <div class="grid grid-cols-1 md:grid-cols-2 gap-4">
            {#each platforms as platform (platform.id)}
              {@const isActive = platform.enabled}
              {@const busy = platformBusy === platform.id}
              {@const msg = platformMsg[platform.id]}
              <div class="rounded-xl border-2 p-4 transition
                          {isActive ? 'border-blue-500 bg-blue-50/50 dark:bg-blue-900/10' : 'border-gray-200 dark:border-zinc-700'}">
                <div class="flex items-start justify-between gap-2 mb-1">
                  <label class="flex items-center gap-2 min-w-0 cursor-pointer" title={platform.api_key ? '' : $t('platform_key_missing')}>
                    <input
                      type="checkbox"
                      class="w-4 h-4 rounded accent-blue-600 shrink-0"
                      checked={isActive}
                      disabled={busy || (!isActive && !platform.api_key)}
                      onchange={(e) => setPlatformEnabled(platform, e.currentTarget)}
                    />
                    <span class="text-sm font-semibold text-gray-800 dark:text-gray-100 truncate">{platform.name}</span>
                    <span class="text-xs text-gray-500 dark:text-gray-400 shrink-0">{$t('platform_enable_label')}</span>
                  </label>
                  {#if isActive}
                    <span class="shrink-0 text-xs px-2 py-0.5 rounded-full bg-blue-600 text-white">{$t('platform_active_badge')}</span>
                  {/if}
                </div>
                <p class="text-xs text-gray-400 dark:text-gray-500 mb-3 ml-6 truncate">{platform.api_base}</p>

                <div class="flex gap-2">
                  <div class="relative flex-1 min-w-0">
                    <input
                      type={keyVisible[platform.id] ? 'text' : 'password'}
                      bind:value={keyDrafts[platform.id]}
                      placeholder={$t('platform_api_key_ph')}
                      autocomplete="off"
                      class="w-full px-3 py-2 pr-14 rounded-lg border border-gray-300 dark:border-zinc-700
                             bg-white dark:bg-zinc-950 text-gray-900 dark:text-gray-100 text-sm font-mono
                             focus:outline-none focus:ring-2 focus:ring-blue-500"
                    />
                    <button
                      type="button"
                      onclick={() => (keyVisible = { ...keyVisible, [platform.id]: !keyVisible[platform.id] })}
                      class="absolute right-2 top-1/2 -translate-y-1/2 text-xs text-gray-500 hover:text-gray-700 dark:hover:text-gray-200"
                    >{keyVisible[platform.id] ? $t('btn_hide_key') : $t('btn_show_key')}</button>
                  </div>
                  <button
                    onclick={() => savePlatformKey(platform.id)}
                    disabled={busy}
                    class="px-3 py-2 rounded-lg bg-blue-600 hover:bg-blue-700 text-white text-sm font-medium
                           disabled:opacity-60 disabled:cursor-not-allowed inline-flex items-center gap-1.5"
                  >
                    {#if busy}<Icon icon="carbon:loading" class="w-4 h-4 animate-spin" />{/if}
                    {$t('btn_save_key')}
                  </button>
                  <button
                    onclick={() => testPlatformKey(platform.id)}
                    disabled={busy || !(keyDrafts[platform.id] ?? '').trim()}
                    class="px-3 py-2 rounded-lg border border-gray-300 dark:border-zinc-700 text-sm text-gray-700 dark:text-gray-200
                           hover:bg-gray-50 dark:hover:bg-zinc-800 disabled:opacity-60 disabled:cursor-not-allowed"
                  >{$t('btn_test_key')}</button>
                </div>

                <label for="device-{platform.id}" class="block mt-3 mb-1 text-xs font-medium text-gray-700 dark:text-gray-300">{$t('device_id_label')}</label>
                <div class="flex gap-2">
                  <input
                    id="device-{platform.id}"
                    type="text"
                    inputmode="numeric"
                    bind:value={deviceDrafts[platform.id]}
                    placeholder={platform.default_device_id || $t('device_id_ph')}
                    class="flex-1 min-w-0 px-3 py-2 rounded-lg border border-gray-300 dark:border-zinc-700
                           bg-white dark:bg-zinc-950 text-gray-900 dark:text-gray-100 text-sm font-mono
                           focus:outline-none focus:ring-2 focus:ring-blue-500"
                  />
                  <button
                    onclick={() => saveDeviceId(platform.id)}
                    disabled={busy || (deviceDrafts[platform.id] ?? '').trim() === (platform.device_id ?? '')}
                    class="px-3 py-2 rounded-lg bg-blue-600 hover:bg-blue-700 text-white text-sm font-medium
                           disabled:opacity-60 disabled:cursor-not-allowed"
                  >{$t('btn_save_key')}</button>
                </div>
                <p class="mt-1 text-xs text-gray-400 dark:text-gray-500">
                  {platform.default_device_id ? $t('device_id_hint_default', { id: platform.default_device_id }) : $t('device_id_hint')}
                </p>

                <p class="mt-2 text-xs flex items-center gap-1
                          {msg ? (msg.ok ? 'text-green-600 dark:text-green-400' : 'text-red-600 dark:text-red-400') : 'text-gray-400'}">
                  {#if msg}
                    <Icon icon={msg.ok ? 'carbon:checkmark' : 'carbon:warning'} class="w-4 h-4 shrink-0" /> {msg.text}
                  {:else}
                    {platform.api_key ? $t('platform_key_saved') : $t('platform_key_missing')}
                  {/if}
                </p>
              </div>
            {/each}
          </div>
        </div>

        <!-- Country + Upload card -->
        <div class="bg-white dark:bg-zinc-900 rounded-xl border border-gray-200 dark:border-zinc-800 shadow-sm p-6">
          <div class="mb-3 flex flex-wrap items-center gap-x-4 gap-y-1 text-xs font-medium text-blue-600 dark:text-blue-400">
            <span class="flex items-center gap-1"><Icon icon="carbon:cloud-upload" class="w-4 h-4" /> {$t('platform_upload_target')}</span>
            {#each enabledPlatforms as platform (platform.id)}
              <label class="inline-flex items-center gap-1.5 text-sm text-gray-700 dark:text-gray-200 cursor-pointer">
                <input type="checkbox" class="rounded accent-blue-600" checked={uploadTargets.has(platform.id)}
                  disabled={!platform.api_key} onchange={() => toggleUploadTarget(platform.id)} />
                {platform.name}
              </label>
            {:else}
              <span class="text-red-600 dark:text-red-400">{$t('err_no_platform_selected')}</span>
            {/each}
          </div>
          <div class="flex flex-col sm:flex-row sm:items-end gap-4 mb-4">
            <div class="flex-1">
              <label for="country" class="block text-xs font-medium text-gray-700 dark:text-gray-300 mb-1.5">
                {$t('country_code_label')}
              </label>
              <div class="relative">
                <input
                  type="text"
                  bind:value={countryFilter}
                  placeholder={$t('country_search_ph')}
                  class="w-full px-3 py-2 pr-8 rounded-lg border border-gray-300 dark:border-zinc-700
                         bg-white dark:bg-zinc-950 text-gray-900 dark:text-gray-100 text-sm
                         focus:outline-none focus:ring-2 focus:ring-blue-500"
                />
                {#if countryFilter}
                  <button
                    onclick={() => countryFilter = ''}
                    class="absolute right-2 top-1/2 -translate-y-1/2 text-gray-400 hover:text-gray-600 dark:hover:text-gray-200"
                  >
                    <Icon icon="carbon:close" class="w-4 h-4" />
                  </button>
                {/if}
              </div>
              <select
                id="country"
                bind:value={selectedCountry}
                onchange={() => { if (autoUpload) saveAutoUpload(); }}
                class="w-full px-3 py-2 rounded-lg border border-gray-300 dark:border-zinc-700
                       bg-white dark:bg-zinc-950 text-gray-900 dark:text-gray-100 text-sm
                       focus:outline-none focus:ring-2 focus:ring-blue-500 mt-1"
              >
                {#each filteredCountries as country}
                  <option value={country.id}>{country.prefix} {country.name} ({country.id})</option>
                {/each}
              </select>
            </div>
              <div class="flex items-center gap-2">
                <label class="inline-flex items-center gap-1.5 text-sm text-gray-700 dark:text-gray-300 whitespace-nowrap" title={$t('platform_auto_hint')}>
                  <input type="checkbox" class="rounded accent-blue-500" bind:checked={autoUpload} onchange={saveAutoUpload} />
                  {$t('platform_auto')}
                </label>
                <button
                  onclick={handleUpload}
                  disabled={uploading || selected.size === 0}
                  class="px-5 py-2 rounded-lg bg-green-600 hover:bg-green-700 text-white text-sm font-medium
                         disabled:opacity-60 disabled:cursor-not-allowed inline-flex items-center justify-center gap-2"
                >
                  {#if uploading}
                    <Icon icon="carbon:loading" class="w-4 h-4 animate-spin" />
                    {$t('uploading')}
                  {:else}
                    <Icon icon="carbon:cloud-upload" class="w-4 h-4" />
                    {$t('btn_upload_platform')}
                  {/if}
                </button>
                <button
                  onclick={handleDelete}
                  disabled={deleting}
                  class="px-5 py-2 rounded-lg bg-red-600 hover:bg-red-700 text-white text-sm font-medium
                         disabled:opacity-60 disabled:cursor-not-allowed inline-flex items-center justify-center gap-2"
                >
                  {#if deleting}
                    <Icon icon="carbon:loading" class="w-4 h-4 animate-spin" />
                    {$t('deleting')}
                  {:else}
                    <Icon icon="carbon:delete" class="w-4 h-4" />
                    {$t('btn_delete_from_platform')}
                  {/if}
                </button>
              </div>
          </div>

          <p class="mb-4 text-xs text-gray-500 dark:text-gray-400">{$t('platform_auto_hint')}</p>
          {#if autoError}
            <div class="mb-4 text-xs text-red-600 dark:text-red-400 bg-red-50 dark:bg-red-900/20 rounded-lg p-3">{autoError}</div>
          {/if}

          {#if uploadResult}
            <div class="mb-4 text-xs text-green-600 dark:text-green-400 bg-green-50 dark:bg-green-900/20 rounded-lg p-3">
              <p class="font-medium">{$t('msg_upload_success', { n: uploadResult.uploaded_count ?? 0 })}</p>
              {#if uploadResult.batch_ids?.length}
                <p class="mt-1">{$t('batch_ids')}: {uploadResult.batch_ids.join(', ')}</p>
              {/if}
              {#each uploadResult.platforms ?? [] as result}
                <p class="mt-1 {result.ok ? '' : 'text-red-600 dark:text-red-400'}">{result.name}: {result.ok ? 'OK' : result.error}</p>
              {/each}
            </div>
          {/if}
          {#if uploadError}
            <div class="mb-4 text-xs text-red-600 dark:text-red-400 bg-red-50 dark:bg-red-900/20 rounded-lg p-3 flex items-start gap-2">
              <Icon icon="carbon:warning" class="w-4 h-4 shrink-0 mt-0.5" />
              <span>{uploadError}</span>
            </div>
          {/if}

          {#if deleteResult}
            <div class="mb-4 text-xs text-green-600 dark:text-green-400 bg-green-50 dark:bg-green-900/20 rounded-lg p-3">
              {deleteResult}
            </div>
          {/if}
          {#if deleteError}
            <div class="mb-4 text-xs text-red-600 dark:text-red-400 bg-red-50 dark:bg-red-900/20 rounded-lg p-3 flex items-start gap-2">
              <Icon icon="carbon:warning" class="w-4 h-4 shrink-0 mt-0.5" />
              <span>{deleteError}</span>
            </div>
          {/if}

          <!-- SIM table -->
          <div class="border border-gray-200 dark:border-zinc-700 rounded-lg overflow-hidden">
            <table class="w-full text-xs">
              <thead class="bg-gray-100 dark:bg-zinc-800">
                <tr>
                  <th class="w-10 px-2 py-2 text-center">
                    <input
                      type="checkbox"
                      checked={selectableCount > 0 && selected.size === selectableCount}
                      onchange={toggleAll}
                      class="rounded accent-blue-500"
                    />
                  </th>
                  <th class="px-3 py-2 text-left font-semibold text-gray-600 dark:text-gray-300">{$t('col_com_port')}</th>
                  <th class="px-3 py-2 text-left font-semibold text-gray-600 dark:text-gray-300">{$t('col_phone_number')}</th>
                  <th class="px-3 py-2 text-left font-semibold text-gray-600 dark:text-gray-300">{$t('col_iccid')}</th>
                  <th class="px-3 py-2 text-left font-semibold text-gray-600 dark:text-gray-300">{$t('col_network_status')}</th>
                  <th class="px-3 py-2 text-left font-semibold text-gray-600 dark:text-gray-300">{$t('col_uploaded_platforms')}</th>
                </tr>
              </thead>
              <tbody>
                {#each sims as sim}
                  {@const hasPhone = !!sim.card?.phone_number}
                  {@const canUpload = canUploadToPlatform(sim)}
                  <tr class="border-t border-gray-100 dark:border-zinc-800 {(hasPhone && canUpload) ? '' : 'opacity-50'}">
                    <td class="px-2 py-2 text-center">
                      <input
                        type="checkbox"
                        checked={selected.has(sim.sim_id)}
                        disabled={!canUpload}
                        onchange={() => toggleSim(sim.sim_id)}
                        class="rounded accent-blue-500"
                      />
                    </td>
                    <td class="px-3 py-2 font-mono text-gray-700 dark:text-gray-200">{sim.com_port ?? '—'}</td>
                    <td class="px-3 py-2 font-mono text-gray-700 dark:text-gray-200">{sim.card?.phone_number ?? '—'}</td>
                    <td class="px-3 py-2 font-mono text-gray-500 dark:text-gray-400">{sim.sim_id}</td>
                    <td class="px-3 py-2 text-gray-600 dark:text-gray-300 whitespace-nowrap">{getNetworkStatusLabel(sim)}</td>
                    <td class="px-3 py-2 text-gray-600 dark:text-gray-300">
                      {#each simPlatforms[sim.sim_id] ?? [] as id}
                        <span class="inline-block mr-1 mb-0.5 px-1.5 py-0.5 rounded bg-blue-100 text-blue-700 dark:bg-blue-900/40 dark:text-blue-300"
                          title={countryName(sim.card?.country_code)}>{platformName(id)}</span>
                      {:else}
                        —
                      {/each}
                    </td>
                  </tr>
                {:else}
                  <tr>
                    <td colspan="6" class="px-6 py-8 text-center text-gray-400">
                      <Icon icon="carbon:sim-card" class="w-8 h-8 mx-auto mb-2 opacity-40" />
                      <p>{$t('no_sim_cards')}</p>
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
          <p class="mt-2 text-xs text-gray-500 dark:text-gray-400">{$t('platform_sim_hint')}</p>
        </div>
      </div>
    {/if}
  </div>
</div>

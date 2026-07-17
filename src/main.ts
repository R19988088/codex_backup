import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { open, save } from '@tauri-apps/plugin-dialog';
import {
  ArchiveRestore,
  Blocks,
  Building2,
  Check,
  ChevronDown,
  CircleAlert,
  CircleCheck,
  createIcons,
  Download,
  Eye,
  EyeOff,
  GitMerge,
  History,
  KeyRound,
  Link,
  LoaderCircle,
  Trash2,
  TriangleAlert,
  X,
} from 'lucide';
import './styles.css';

type UiState = 'loading' | 'idle' | 'dirty' | 'working' | 'success' | 'error';
type ImportMode = 'merge' | 'replace';

interface ProviderProfile {
  providerId: string;
  name: string;
  baseUrl: string;
  apiKey: string;
}

interface HistoryItem {
  id: string;
  providerId: string;
  name: string;
  baseUrl: string;
  lastUsed: number;
}

interface ApplyResult {
  profile: ProviderProfile;
  historySaved: boolean;
  warning?: string;
}

interface OperationProgress {
  stage: string;
  completed: number;
  total: number;
}

interface ImportReport {
  imported: number;
  skipped: number;
  conflicts: string[];
  backupPath?: string;
}

const icons = {
  ArchiveRestore,
  Blocks,
  Building2,
  Check,
  ChevronDown,
  CircleAlert,
  CircleCheck,
  Download,
  Eye,
  EyeOff,
  GitMerge,
  History,
  KeyRound,
  Link,
  LoaderCircle,
  Trash2,
  TriangleAlert,
  X,
};

function element<T extends HTMLElement>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`Missing element: ${id}`);
  return node as T;
}

const surface = document.querySelector<HTMLElement>('.app-surface')!;
const apiKey = element<HTMLInputElement>('api-key');
const providerName = element<HTMLInputElement>('provider-name');
const baseUrl = element<HTMLInputElement>('base-url');
const historySelect = element<HTMLSelectElement>('profile-history');
const deleteProfileButton = element<HTMLButtonElement>('delete-profile');
const toggleKeyButton = element<HTMLButtonElement>('toggle-key');
const applyButton = element<HTMLButtonElement>('apply-config');
const exportButton = element<HTMLButtonElement>('export-data');
const mergeButton = element<HTMLButtonElement>('merge-import');
const replaceButton = element<HTMLButtonElement>('replace-import');
const operationPanel = element<HTMLElement>('operation-panel');
const operationStage = element<HTMLElement>('operation-stage');
const operationPercent = element<HTMLElement>('operation-percent');
const operationProgress = element<HTMLProgressElement>('operation-progress');
const cancelOperationButton = element<HTMLButtonElement>('cancel-operation');
const statusText = element<HTMLElement>('status-text');
const replaceDialog = element<HTMLDialogElement>('replace-dialog');
const controls = [
  apiKey,
  providerName,
  baseUrl,
  historySelect,
  deleteProfileButton,
  toggleKeyButton,
  applyButton,
  exportButton,
  mergeButton,
  replaceButton,
];

let state: UiState = 'loading';
const isTauri = '__TAURI_INTERNALS__' in window;

function renderIcons(): void {
  createIcons({ icons });
}

function setState(next: UiState, message: string): void {
  state = next;
  surface.dataset.state = next;
  const blocked = next === 'loading' || next === 'working';
  controls.forEach((control) => {
    control.disabled = blocked;
  });
  deleteProfileButton.disabled = blocked || !historySelect.value;
  statusText.textContent = message;
  const icon = next === 'success'
    ? 'circle-check'
    : next === 'error'
      ? 'circle-alert'
      : next === 'loading' || next === 'working'
        ? 'loader-circle'
        : next === 'dirty'
          ? 'circle-alert'
          : 'circle-check';
  element<HTMLElement>('status-icon').setAttribute('data-lucide', icon);
  renderIcons();
}

function fillForm(profile: ProviderProfile): void {
  apiKey.value = profile.apiKey;
  providerName.value = profile.name;
  baseUrl.value = profile.baseUrl;
}

function readForm(): ProviderProfile {
  return {
    providerId: '',
    apiKey: apiKey.value,
    name: providerName.value,
    baseUrl: baseUrl.value,
  };
}

function renderHistory(items: HistoryItem[], selectedId = ''): void {
  historySelect.replaceChildren(new Option('选择历史配置', ''));
  for (const item of items) {
    historySelect.add(new Option(`${item.name}  ·  ${item.baseUrl}`, item.id));
  }
  historySelect.value = selectedId;
  deleteProfileButton.disabled = state === 'loading' || state === 'working' || !selectedId;
}

async function refreshHistory(selectedId = ''): Promise<void> {
  const items = await invoke<HistoryItem[]>('list_profiles');
  renderHistory(items, selectedId);
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function setWorking(message: string, cancellable = false): void {
  operationPanel.setAttribute('aria-hidden', 'false');
  operationStage.textContent = message;
  operationPercent.textContent = '0%';
  operationProgress.value = 0;
  setState('working', message);
  cancelOperationButton.setAttribute('aria-hidden', String(!cancellable));
  cancelOperationButton.disabled = !cancellable;
}

function finishWorking(next: 'idle' | 'success' | 'error', message: string): void {
  operationPanel.setAttribute('aria-hidden', 'true');
  cancelOperationButton.setAttribute('aria-hidden', 'true');
  cancelOperationButton.disabled = true;
  setState(next, message);
}

function defaultExportName(): string {
  return `codex-backup-${new Date().toISOString().slice(0, 10)}.codexbridge`;
}

async function confirmReplace(): Promise<boolean> {
  replaceDialog.showModal();
  return new Promise((resolve) => {
    replaceDialog.addEventListener('close', () => resolve(replaceDialog.returnValue === 'confirm'), {
      once: true,
    });
  });
}

async function chooseAndImport(mode: ImportMode): Promise<void> {
  if (mode === 'replace' && !(await confirmReplace())) return;
  const path = await open({
    multiple: false,
    directory: false,
    filters: [{ name: 'Codex Bridge', extensions: ['codexbridge'] }],
  });
  if (!path) return;

  setWorking(mode === 'merge' ? '正在合并工作数据' : '正在替换工作数据');
  try {
    const report = await invoke<ImportReport>('import_data', { path, mode });
    const conflictText = report.conflicts.length ? `，${report.conflicts.length} 个冲突已保留` : '';
    const backupText = report.backupPath ? '，已创建自动备份' : '';
    finishWorking('success', `导入完成：${report.imported} 项，跳过 ${report.skipped} 项${conflictText}${backupText}`);
  } catch (error) {
    finishWorking('error', errorMessage(error));
  }
}

async function initialize(): Promise<void> {
  if (!isTauri) {
    fillForm({
      providerId: 'openai-compatible',
      apiKey: 'sk-codex-bridge-preview',
      name: 'OpenAI Compatible',
      baseUrl: 'https://api.example.com/v1',
    });
    renderHistory([], '');
    setState('idle', '当前配置已读取');
    return;
  }

  try {
    const [profile, items] = await Promise.all([
      invoke<ProviderProfile>('get_current_config'),
      invoke<HistoryItem[]>('list_profiles'),
    ]);
    fillForm(profile);
    renderHistory(items);
    setState('idle', '当前配置已读取');
  } catch (error) {
    setState('error', errorMessage(error));
  }
}

[apiKey, providerName, baseUrl].forEach((input) => {
  input.addEventListener('input', () => {
    if (state !== 'loading' && state !== 'working') {
      setState('dirty', '配置已修改，尚未应用');
    }
  });
});

toggleKeyButton.addEventListener('click', () => {
  const visible = apiKey.type === 'text';
  apiKey.type = visible ? 'password' : 'text';
  toggleKeyButton.title = visible ? '显示 API Key' : '隐藏 API Key';
  toggleKeyButton.ariaLabel = toggleKeyButton.title;
  const currentIcon = toggleKeyButton.querySelector('[data-lucide]')!;
  const icon = document.createElement('i');
  currentIcon.replaceWith(icon);
  icon.setAttribute('data-lucide', visible ? 'eye' : 'eye-off');
  renderIcons();
});

historySelect.addEventListener('change', async () => {
  deleteProfileButton.disabled = !historySelect.value;
  if (!historySelect.value) return;
  setState('loading', '正在读取历史配置');
  try {
    const profile = await invoke<ProviderProfile>('get_profile', { id: historySelect.value });
    fillForm(profile);
    setState('dirty', `已载入 ${profile.name}，点击应用后生效`);
  } catch (error) {
    setState('error', errorMessage(error));
  }
});

deleteProfileButton.addEventListener('click', async () => {
  const id = historySelect.value;
  if (!id) return;
  setState('loading', '正在删除历史配置');
  try {
    await invoke('delete_profile', { id });
    await refreshHistory();
    setState('success', '历史配置已删除，当前配置未更改');
  } catch (error) {
    setState('error', errorMessage(error));
  }
});

applyButton.addEventListener('click', async () => {
  setState('working', '正在应用配置');
  try {
    const result = await invoke<ApplyResult>('apply_config', { profile: readForm() });
    fillForm(result.profile);
    await refreshHistory();
    setState(
      'success',
      result.historySaved ? '配置已应用并保存到历史' : `配置已应用，但历史未保存：${result.warning ?? '系统凭据库不可用'}`,
    );
  } catch (error) {
    setState('error', errorMessage(error));
  }
});

exportButton.addEventListener('click', async () => {
  const path = await save({
    defaultPath: defaultExportName(),
    filters: [{ name: 'Codex Bridge', extensions: ['codexbridge'] }],
  });
  if (!path) return;
  setWorking('正在导出轻量工作数据', true);
  try {
    const output = await invoke<string>('export_data', { path });
    finishWorking('success', `数据已导出到 ${output}`);
  } catch (error) {
    const message = errorMessage(error);
    finishWorking(message.includes('取消') ? 'idle' : 'error', message);
  }
});

cancelOperationButton.addEventListener('click', async () => {
  cancelOperationButton.disabled = true;
  operationStage.textContent = '正在取消导出';
  statusText.textContent = '正在取消导出';
  try {
    await invoke('cancel_operation');
  } catch (error) {
    finishWorking('error', errorMessage(error));
  }
});

mergeButton.addEventListener('click', () => void chooseAndImport('merge'));
replaceButton.addEventListener('click', () => void chooseAndImport('replace'));

if (isTauri) {
  void listen<OperationProgress>('operation-progress', ({ payload }) => {
    const percent = payload.total > 0 ? Math.min(100, Math.round((payload.completed / payload.total) * 100)) : 0;
    operationStage.textContent = payload.stage;
    operationPercent.textContent = `${percent}%`;
    operationProgress.value = percent;
  });
}

renderIcons();
void initialize();

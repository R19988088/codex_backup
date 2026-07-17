import './styles.css';

document.querySelector<HTMLDivElement>('#app')!.innerHTML = `
  <main class="boot-shell">
    <h1>Codex Bridge</h1>
    <p id="boot-status">正在读取配置</p>
  </main>
`;

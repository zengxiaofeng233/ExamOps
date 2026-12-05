import { afterEach, describe, expect, it, vi } from 'vitest'
import { createApp, h, nextTick, type App } from 'vue'
import ProfileDialog from '../ProfileDialog.vue'
import { ModelService } from '@/services/ai'

vi.mock('@/services/ai', () => ({
  ModelService: {
    detectHarnesses: vi.fn(),
    fetchModels: vi.fn(),
    test: vi.fn(),
    save: vi.fn()
  }
}))

let app: App | undefined
afterEach(() => {
  app?.unmount()
  document.body.innerHTML = ''
  vi.resetAllMocks()
})

describe('ProfileDialog local Harness flow', () => {
  it('auto-detects local harnesses, tests connection, and saves without API key', async () => {
    vi.mocked(ModelService.detectHarnesses).mockResolvedValue([
      {
        id: 'antigravity',
        label: 'Antigravity',
        description: 'Google 账号免 API 调用',
        available: false,
        ready: false,
        binary_path: null,
        detail: '未检测到 agy'
      },
      {
        id: 'workbuddy',
        label: 'WorkBuddy',
        description: '腾讯桌面端',
        available: true,
        ready: true,
        binary_path: 'D:\\WorkBuddy\\resources\\app.asar.unpacked\\cli\\bin\\codebuddy',
        detail: 'WorkBuddy（国内版）运行中，可直接免 API 调用'
      }
    ])
    vi.mocked(ModelService.test).mockResolvedValue({
      ok: true,
      latency_ms: 320,
      reply: '你好',
      model: 'WorkBuddy (默认)'
    })
    vi.mocked(ModelService.save).mockResolvedValue({
      profile: {
        id: 1,
        name: 'WorkBuddy',
        provider_kind: 'harness',
        harness: 'workbuddy',
        base_url: '',
        model: '',
        temperature: 0.3,
        top_p: null,
        max_output_tokens: 4096,
        context_window: 64000,
        timeout_secs: 180,
        json_mode: false,
        is_default: true,
        has_key: false,
        key_storage: 'none',
        key_hint: null,
        created_at: '',
        updated_at: ''
      },
      warning: null
    })

    const onSaved = vi.fn()
    const host = document.createElement('div')
    document.body.append(host)
    app = createApp({
      setup: () => () =>
        h(ProfileDialog, {
          open: true,
          profile: null,
          initialMode: 'harness',
          onSaved
        })
    })
    app.mount(host)

    await vi.waitFor(() => {
      expect(document.body.textContent).toContain('WorkBuddy（国内版）运行中')
    })

    // Auto-picked the first ready harness ('workbuddy').
    const nameInput = document.body.querySelector<HTMLInputElement>('#p-name')!
    expect(nameInput.value).toBe('WorkBuddy')

    const testBtn = [...document.body.querySelectorAll<HTMLButtonElement>('button')].find(b =>
      b.textContent?.includes('测试连接')
    )!
    testBtn.click()
    await nextTick()
    await vi.waitFor(() => {
      expect(document.body.textContent).toContain('连接成功：320 ms')
    })
    expect(ModelService.test).toHaveBeenCalledWith(
      expect.objectContaining({
        provider_kind: 'harness',
        harness: 'workbuddy',
        api_key: ''
      })
    )

    const form = document.body.querySelector<HTMLFormElement>('#profile-form')!
    form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }))
    await vi.waitFor(() => expect(onSaved).toHaveBeenCalledTimes(1))
  })

  it('connects the standalone WorkBuddy CLI without a desktop sidecar', async () => {
    vi.mocked(ModelService.detectHarnesses).mockResolvedValue([
      {
        id: 'workbuddy_cli',
        label: 'WorkBuddy CLI (ACP)',
        description: '官方 ACP 独立模式',
        available: true,
        ready: true,
        binary_path: 'C:\\nodejs\\node.exe',
        detail: '已检测到独立 CLI；如未登录，请运行 `codebuddy`'
      }
    ])
    vi.mocked(ModelService.test).mockRejectedValue(
      new Error('WorkBuddy Code CLI 尚未登录。请在终端运行 `codebuddy` 完成登录')
    )

    const host = document.createElement('div')
    document.body.append(host)
    app = createApp({
      setup: () => () =>
        h(ProfileDialog, {
          open: true,
          profile: null,
          initialMode: 'harness'
        })
    })
    app.mount(host)

    await vi.waitFor(() => {
      expect(document.body.textContent).toContain('官方 ACP 协议启动独立 WorkBuddy Code CLI')
    })
    const nameInput = document.body.querySelector<HTMLInputElement>('#p-name')!
    expect(nameInput.value).toBe('WorkBuddy CLI (ACP)')

    const testBtn = [...document.body.querySelectorAll<HTMLButtonElement>('button')].find(b =>
      b.textContent?.includes('测试连接')
    )!
    testBtn.click()
    await vi.waitFor(() => {
      expect(document.body.textContent).toContain('请在终端运行 `codebuddy` 完成登录')
    })
    expect(ModelService.test).toHaveBeenCalledWith(
      expect.objectContaining({
        provider_kind: 'harness',
        harness: 'workbuddy_cli',
        api_key: ''
      })
    )
  })
})

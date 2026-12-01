import { Command, MenuItem, Panel, Plugin, Style } from "@opencode/plugin/gui"
import { createEffect, createSignal, For, on, onCleanup, Show } from "solid-js"
import { anchorFromSelection, hit, HIGHLIGHT, HIGHLIGHT_FOCUS, rangesFor, type Anchor } from "./anchor"
import { createBranch, listBranches, parentOf, type Branch } from "./branches"

const css = `
::highlight(${HIGHLIGHT}) { background-color: rgb(250 204 21 / 0.28); text-decoration: underline dotted rgb(202 138 4); }
::highlight(${HIGHLIGHT_FOCUS}) { background-color: rgb(250 204 21 / 0.6); }
.burrow-rail { display: flex; flex-direction: column; gap: 10px; padding: 12px; overflow: auto; height: 100%; font-size: 13px; }
.burrow-card { border: 1px solid var(--border-weak-base, #8884); border-radius: 8px; padding: 10px; cursor: pointer; }
.burrow-card[data-focused="true"] { border-color: rgb(202 138 4); box-shadow: 0 0 0 1px rgb(202 138 4); }
.burrow-quote { font-style: italic; opacity: .75; border-left: 3px solid rgb(250 204 21); padding-left: 8px; margin-bottom: 6px; }
.burrow-question { font-weight: 600; margin-bottom: 6px; }
.burrow-answer { max-height: 180px; overflow: hidden; opacity: .9; }
.burrow-empty { opacity: .6; }
`

export default Plugin.define({
  i18n: {
    en: {
      "command.ask": "Ask about selection in a branch",
      "command.branches": "Show branches",
      "panel.title": "Branches",
      "ask.title": "Ask in a branch",
      "ask.placeholder": "What do you want to know about this passage?",
      "ask.noSelection": "Select text in a response first",
      "ask.created": "Branch created",
      "ask.failed": "Could not create the branch",
    },
  },
  setup(ctx) {
    ctx.add(Style, css)

    const [branches, setBranches] = createSignal<readonly Branch[]>([])
    const [parent, setParent] = createSignal<Anchor>()
    const [focused, setFocused] = createSignal<string>()
    let painted: { id: string; range: Range }[] = []

    const paint = () => {
      const id = ctx.sessions.current()?.id
      painted = id
        ? branches()
            .filter((branch) => branch.anchor.sessionID === id)
            .flatMap((branch) => rangesFor(branch.anchor).map((range) => ({ id: branch.id, range })))
        : []
      CSS.highlights.set(HIGHLIGHT, new Highlight(...painted.map((item) => item.range)))
      CSS.highlights.set(
        HIGHLIGHT_FOCUS,
        new Highlight(...painted.filter((item) => item.id === focused()).map((item) => item.range)),
      )
      // Read by the spike's end-to-end test.
      ;(window as unknown as { __burrow?: object }).__burrow = {
        session: id,
        parent: parent()?.sessionID,
        focused: focused(),
        branches: branches().map((branch) => branch.id),
        painted: painted.map((item) => ({ id: item.id, text: item.range.toString() })),
      }
    }

    let refreshing: Promise<void> | undefined
    const refresh = () =>
      (refreshing ??= (async () => {
        const session = ctx.sessions.current()
        if (!session) return void setBranches([])
        const client = session.server.client
        const [list, up] = await Promise.all([
          listBranches(client, session.id, session.directory),
          parentOf(client, session.id),
        ])
        if (ctx.signal.aborted || ctx.sessions.current()?.id !== session.id) return
        setBranches(list)
        setParent(up)
        paint()
      })().finally(() => (refreshing = undefined)))

    // The timeline is virtualized: messages mount and unmount as you scroll, so repaint after DOM changes.
    let frame = 0
    const observer = new MutationObserver(() => {
      if (!frame) frame = requestAnimationFrame(() => ((frame = 0), paint()))
    })
    observer.observe(document.body, { childList: true, subtree: true, characterData: true })
    const timer = setInterval(() => void refresh(), 2500)
    createEffect(on(() => ctx.sessions.current()?.key, () => void refresh()))
    createEffect(on(focused, paint))

    const openRail = () => {
      const session = ctx.sessions.current()
      if (session) ctx.layout.open(`${ctx.id}:branches`, session)
    }

    // Clicking a highlight focuses its branch in the rail.
    const onClick = (event: MouseEvent) => {
      if (window.getSelection()?.isCollapsed === false) return
      const found = hit(painted, event.clientX, event.clientY)
      if (!found) return
      setFocused(found.id)
      openRail()
    }
    document.addEventListener("click", onClick, true)

    onCleanup(() => {
      observer.disconnect()
      clearInterval(timer)
      cancelAnimationFrame(frame)
      document.removeEventListener("click", onClick, true)
      CSS.highlights.delete(HIGHLIGHT)
      CSS.highlights.delete(HIGHLIGHT_FOCUS)
    })

    const ask = async () => {
      const session = ctx.sessions.current()
      if (!session) return
      // Capture before the dialog takes focus and clears the selection.
      const anchor = anchorFromSelection(window.getSelection(), session.id)
      if (!anchor) return void ctx.toast.show({ title: ctx.t("ask.noSelection"), variant: "error" })
      const question = await ctx.dialogs.prompt({
        title: ctx.t("ask.title"),
        description: `“${anchor.quote.exact.slice(0, 200)}”`,
        placeholder: ctx.t("ask.placeholder"),
      })
      if (!question?.trim() || ctx.signal.aborted) return
      try {
        const id = await createBranch(session.server.client, session.id, anchor, question.trim())
        setFocused(id)
        await refresh()
        openRail()
        ctx.toast.show({ title: ctx.t("ask.created"), variant: "success" })
      } catch (error) {
        ctx.toast.show({ title: ctx.t("ask.failed"), description: String(error), variant: "error" })
      }
    }

    ctx.add(Command, (): Command => ({
      id: "ask",
      title: ctx.t("command.ask"),
      section: "session",
      bind: "mod+shift+k",
      editable: true,
      enabled: !!ctx.sessions.current(),
      run: () => void ask(),
    }))
    ctx.add(Command, (): Command => ({
      id: "branches",
      title: ctx.t("command.branches"),
      section: "session",
      enabled: !!ctx.sessions.current(),
      run: openRail,
    }))
    ctx.add(MenuItem, { menu: "session.panel", id: "branches", title: ctx.t("panel.title"), run: openRail })

    const tab = { id: "branches", title: ctx.t("panel.title"), closable: "hover" as const }
    ctx.add(Panel, {
      id: "branches",
      region: "side",
      list: (input) => (input.open.includes("branches") ? [tab] : []),
      render: (props) => {
        const open = (id: string) => ctx.tabs.open({ server: props.session.server.id, id }, { focus: true })
        return (
          <div class="burrow-rail" data-burrow-rail>
            <Show when={parent()}>
              {(up) => (
                <ctx.ui.Button variant="ghost" size="small" onClick={() => open(up().sessionID)}>
                  ↑ Back to parent
                </ctx.ui.Button>
              )}
            </Show>
            <Show when={branches().length} fallback={<div class="burrow-empty">Select text and press Ctrl+Shift+K.</div>}>
              <For each={branches()}>
                {(branch) => (
                  <div
                    class="burrow-card"
                    data-burrow-branch={branch.id}
                    data-focused={String(focused() === branch.id)}
                    onClick={() => setFocused(branch.id)}
                    onDblClick={() => open(branch.id)}
                  >
                    <div class="burrow-quote">{branch.anchor.quote.exact.slice(0, 160)}</div>
                    <div class="burrow-question">{branch.question}</div>
                    <div class="burrow-answer">
                      <Show when={branch.answer} fallback={<ctx.ui.Loader />}>
                        {(text) => <ctx.ui.Markdown text={text()} />}
                      </Show>
                    </div>
                    <ctx.ui.Button variant="ghost" size="small" onClick={() => open(branch.id)}>
                      Open branch →
                    </ctx.ui.Button>
                  </div>
                )}
              </For>
            </Show>
          </div>
        )
      },
    })
  },
})

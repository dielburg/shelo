import { useEffect, useRef, useState, useCallback } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { readText } from "@tauri-apps/plugin-clipboard-manager";
import { KeyBinding, matchesBinding } from "../lib/shortcuts";
import ConnectionScreen, { ConnectionStage } from "./ConnectionScreen";
import "@xterm/xterm/css/xterm.css";

const FONT_FAMILY = "'JetBrainsMono Nerd Font', 'JetBrains Mono', monospace";
const fontsReady = Promise.all([
  document.fonts.load("400 13px 'JetBrains Mono'"),
  document.fonts.load("700 13px 'JetBrains Mono'"),
]).catch(() => {});

interface Props {
  sessionId: number;
  isFocused: boolean;
  isVisible: boolean;
  kind: "terminal" | "ssh";
  hostId?: number;
  onClose?: () => void;
  terminalBindings?: { copy: KeyBinding; paste: KeyBinding; selectAll: KeyBinding };
  fontSize?: number;
  zoom?: number;
  onZoomIn?: () => void;
  onZoomOut?: () => void;
  onZoomReset?: () => void;
  onZoomChange?: (zoom: number) => void;
}

interface PtyOutput {
  session_id: number;
  data: string;
}

interface SshStatusEvent {
  session_id: number;
  stage: string;
  message: string;
  fingerprint?: string;
  expected_fingerprint?: string;
  hop_current?: number;
  hop_total?: number;
  hop_label?: string;
}

export default function TerminalPane({ sessionId, isFocused, isVisible, kind, hostId, onClose, terminalBindings, fontSize = 13, zoom = 100, onZoomIn, onZoomOut, onZoomReset, onZoomChange }: Props) {
  const containerRef = useRef<HTMLDivElement>(null);
  const termRef = useRef<Terminal | null>(null);
  const fitAddonRef = useRef<FitAddon | null>(null);
  const [sshConnected, setSshConnected] = useState(kind !== "ssh");
  const [sshDisconnected, setSshDisconnected] = useState(false);
  const [sshStages, setSshStages] = useState<ConnectionStage[]>([]);
  const [toast, setToast] = useState<string | null>(null);
  const [ctxMenu, setCtxMenu] = useState<{ x: number; y: number } | null>(null);
  const toastTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  const [autoReconnect, setAutoReconnect] = useState(false);
  const [reconnectRetryLimit, setReconnectRetryLimit] = useState(3);
  const [countdown, setCountdown] = useState<number | null>(null);
  const [retryAttempt, setRetryAttempt] = useState(0);
  const countdownRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const settingsLoaded = useRef(false);

  const autoReconnectRef = useRef(autoReconnect);
  autoReconnectRef.current = autoReconnect;
  const reconnectRetryLimitRef = useRef(reconnectRetryLimit);
  reconnectRetryLimitRef.current = reconnectRetryLimit;
  const retryAttemptRef = useRef(retryAttempt);
  retryAttemptRef.current = retryAttempt;

  const showToast = useCallback((msg: string) => {
    if (toastTimer.current) clearTimeout(toastTimer.current);
    setToast(msg);
    toastTimer.current = setTimeout(() => setToast(null), 1500);
  }, []);

  const showToastRef = useRef(showToast);
  showToastRef.current = showToast;

  useEffect(() => {
    if (settingsLoaded.current) return;
    settingsLoaded.current = true;
    invoke("get_settings").then((s: unknown) => {
      const settings = s as Record<string, unknown>;
      if (typeof settings.autoReconnect === "boolean") setAutoReconnect(settings.autoReconnect);
      if (typeof settings.reconnectRetryLimit === "number") setReconnectRetryLimit(settings.reconnectRetryLimit);
    }).catch(console.error);
  }, []);

  const clearCountdown = useCallback(() => {
    if (countdownRef.current) {
      clearTimeout(countdownRef.current);
      countdownRef.current = null;
    }
    setCountdown(null);
  }, []);

  const handleAutoReconnectChange = useCallback(async (enabled: boolean) => {
    setAutoReconnect(enabled);
    try {
      const s = await invoke("get_settings") as Record<string, unknown>;
      await invoke("set_settings", { settings: { ...s, autoReconnect: enabled } });
    } catch (e) {
      console.error("Failed to save settings:", e);
    }
    if (!enabled) {
      clearCountdown();
    }
  }, [clearCountdown]);

  const handleCancelCountdown = useCallback(() => {
    clearCountdown();
    setRetryAttempt(0);
  }, [clearCountdown]);

  const bindingsRef = useRef(terminalBindings);
  bindingsRef.current = terminalBindings;

  const zoomInRef = useRef(onZoomIn);
  zoomInRef.current = onZoomIn;
  const zoomOutRef = useRef(onZoomOut);
  zoomOutRef.current = onZoomOut;
  const zoomResetRef = useRef(onZoomReset);
  zoomResetRef.current = onZoomReset;
  const zoomChangeRef = useRef(onZoomChange);
  zoomChangeRef.current = onZoomChange;
  const zoomRef = useRef(zoom);
  zoomRef.current = zoom;

  const handleCtxCopy = useCallback(() => {
    const term = termRef.current;
    if (!term) return;
    const sel = term.getSelection();
    if (sel) {
      navigator.clipboard.writeText(sel).catch(console.error);
      showToast("Copied");
    }
    setCtxMenu(null);
    term.focus();
  }, [showToast]);

  const handleCtxPaste = useCallback(() => {
    const term = termRef.current;
    if (!term) return;
    readText().then(text => {
      if (text) {
        term.paste(text);
        showToast("Pasted");
      }
    }).catch(console.error);
    setCtxMenu(null);
    term.focus();
  }, [showToast]);

  const handleCtxSelectAll = useCallback(() => {
    const term = termRef.current;
    if (term) {
      term.selectAll();
      term.focus();
    }
    setCtxMenu(null);
  }, []);

  const startConnection = useCallback(() => {
    setSshStages([]);
    setSshConnected(false);
    setSshDisconnected(false);

    const term = termRef.current;
    if (!term) return;

    const fitAddon = fitAddonRef.current;
    try { fitAddon?.fit(); } catch {}

    const createArgs: Record<string, unknown> = {
      sessionId,
      rows: term.rows,
      cols: term.cols,
    };
    if (hostId != null) {
      createArgs.hostId = hostId;
    }

    invoke("create_ssh_session", createArgs).catch((err) => {
      setSshStages(prev => [...prev, { stage: "error", message: String(err) }]);
      setSshDisconnected(true);
    });
  }, [sessionId, hostId]);

  const startConnectionRef = useRef(startConnection);
  startConnectionRef.current = startConnection;

  const handleReconnect = useCallback(() => {
    clearCountdown();
    setRetryAttempt(0);
    const term = termRef.current;
    if (term) {
      term.clear();
    }
    startConnection();
  }, [startConnection, clearCountdown]);

  const handleClose = useCallback(() => {
    clearCountdown();
    invoke("close_ssh_session", { sessionId }).catch(console.error);
    onClose?.();
  }, [sessionId, onClose, clearCountdown]);

  useEffect(() => {
    if (!sshDisconnected || !autoReconnect) return;
    if (reconnectRetryLimitRef.current > 0 && retryAttemptRef.current >= reconnectRetryLimitRef.current) return;

    setRetryAttempt(prev => prev + 1);

    let remaining = 5;
    setCountdown(remaining);

    const tick = () => {
      remaining -= 1;
      if (remaining <= 0) {
        countdownRef.current = null;
        setCountdown(null);
        const term = termRef.current;
        if (term) term.clear();
        startConnectionRef.current();
        return;
      }
      setCountdown(remaining);
      countdownRef.current = setTimeout(tick, 1000);
    };

    countdownRef.current = setTimeout(tick, 1000);

    return () => {
      if (countdownRef.current) {
        clearTimeout(countdownRef.current);
        countdownRef.current = null;
      }
      setCountdown(null);
    };
  }, [sshDisconnected, autoReconnect]);

  useEffect(() => {
    if (sshConnected && !sshDisconnected) {
      setRetryAttempt(0);
    }
  }, [sshConnected, sshDisconnected]);

  useEffect(() => {
    if (!containerRef.current) return;

    const term = new Terminal({
      theme: {
        background: "#0b0d12",
        foreground: "#e2e8f0",
        cursor: "#e2e8f0",
        selectionBackground: "#3a4560",
        black: "#1a1d27",
        brightBlack: "#3a4560",
        red: "#ff6b6b",
        brightRed: "#ff8e8e",
        green: "#4ecdc4",
        brightGreen: "#6eddd6",
        yellow: "#ffd93d",
        brightYellow: "#ffe066",
        blue: "#667eea",
        brightBlue: "#8b9df0",
        magenta: "#764ba2",
        brightMagenta: "#9b6fc4",
        cyan: "#4ecdc4",
        brightCyan: "#6eddd6",
        white: "#e2e8f0",
        brightWhite: "#f8fafc",
      },
      fontFamily: FONT_FAMILY,
      fontWeight: 400,
      fontWeightBold: 700,
      fontSize,
      lineHeight: 1.5,
      cursorBlink: true,
      cursorStyle: "block",
      scrollback: 5000,
    });

    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(containerRef.current);

    termRef.current = term;
    fitAddonRef.current = fitAddon;

    const writeCmd = kind === "ssh" ? "write_to_ssh" : "write_to_pty";
    const resizeCmd = kind === "ssh" ? "resize_ssh" : "resize_pty";
    const closeCmd = kind === "ssh" ? "close_ssh_session" : "close_pty_session";

    let disposed = false;
    fontsReady.then(() => {
      if (disposed) return;
      // Re-assigning the font family forces xterm to re-measure the cell size.
      term.options.fontFamily = "monospace";
      term.options.fontFamily = FONT_FAMILY;
      if (!containerRef.current || containerRef.current.offsetParent === null) return;
      try {
        fitAddon.fit();
        invoke(resizeCmd, { sessionId, rows: term.rows, cols: term.cols }).catch(console.error);
      } catch {}
    });

    let initTimer: ReturnType<typeof setTimeout> | null = null;

    if (kind === "ssh") {
      initTimer = setTimeout(() => {
        startConnection();
      }, 150);
    } else {
      initTimer = setTimeout(() => {
        try { fitAddon.fit(); } catch {}
        invoke("create_pty_session", {
          sessionId,
          rows: term.rows,
          cols: term.cols,
        }).catch((err) => {
          term.write(`\r\n\x1b[31mFailed to create session: ${err}\x1b[0m\r\n`);
        });
      }, 150);
    }

    term.attachCustomKeyEventHandler((e: KeyboardEvent) => {
      if (e.type !== "keydown") return true;
      const b = bindingsRef.current;
      if (!b) return true;

      if (matchesBinding(e, b.copy)) {
        e.preventDefault();
        const sel = term.getSelection();
        if (sel) {
          navigator.clipboard.writeText(sel).catch(console.error);
          showToastRef.current("Copied");
        }
        return false;
      }
      if (matchesBinding(e, b.paste)) {
        e.preventDefault();
        readText().then(text => {
          if (text) {
            term.paste(text);
            showToastRef.current("Pasted");
          }
        }).catch(console.error);
        return false;
      }
      if (matchesBinding(e, b.selectAll)) {
        e.preventDefault();
        term.selectAll();
        return false;
      }

      const modKey = navigator.platform.includes("Mac") ? e.metaKey : e.ctrlKey;
      const noOtherMods = navigator.platform.includes("Mac") ? !e.ctrlKey && !e.altKey : !e.metaKey && !e.altKey;
      if (modKey && !e.shiftKey && noOtherMods) {
        if (e.key === "=" || e.key === "+") {
          e.preventDefault();
          zoomInRef.current?.();
          return false;
        }
        if (e.key === "-") {
          e.preventDefault();
          zoomOutRef.current?.();
          return false;
        }
        if (e.key === "0") {
          e.preventDefault();
          zoomResetRef.current?.();
          return false;
        }
      }
      return true;
    });

    term.onData((data) => {
      invoke(writeCmd, { sessionId, data }).catch(console.error);
    });

    const unlistenOutput = listen<PtyOutput>("pty-output", (event) => {
      if (event.payload.session_id === sessionId) {
        term.write(event.payload.data);
      }
    });

    const unlistenSshStatus = kind === "ssh"
      ? listen<SshStatusEvent>("ssh-status", (event) => {
          if (event.payload.session_id === sessionId) {
            const stage: ConnectionStage = {
              stage: event.payload.stage,
              message: event.payload.message,
              fingerprint: event.payload.fingerprint,
              expected_fingerprint: event.payload.expected_fingerprint,
              hop_current: event.payload.hop_current,
              hop_total: event.payload.hop_total,
              hop_label: event.payload.hop_label,
            };
            setSshStages(prev => [...prev, stage]);

            if (event.payload.stage === "connected") {
              setSshConnected(true);
              setSshDisconnected(false);
              requestAnimationFrame(() => {
                try { fitAddon.fit(); } catch {}
                term.focus();
              });
            } else if (event.payload.stage === "disconnected" || event.payload.stage === "error") {
              setSshDisconnected(true);
            }
          }
        })
      : null;

    const ro = new ResizeObserver(() => {
      if (!fitAddonRef.current || !termRef.current) return;
      if (!containerRef.current || containerRef.current.offsetParent === null) return;
      try {
        fitAddonRef.current.fit();
        invoke(resizeCmd, {
          sessionId,
          rows: termRef.current.rows,
          cols: termRef.current.cols,
        }).catch(console.error);
      } catch {}
    });
    ro.observe(containerRef.current);

    const wheelHandler = (e: WheelEvent) => {
      const modKey = navigator.platform.includes("Mac") ? e.metaKey : e.ctrlKey;
      if (!modKey) return;
      e.preventDefault();
      if (e.deltaY < 0) {
        zoomInRef.current?.();
      } else if (e.deltaY > 0) {
        zoomOutRef.current?.();
      }
    };
    containerRef.current.addEventListener("wheel", wheelHandler, { passive: false });

    return () => {
      disposed = true;
      if (initTimer) clearTimeout(initTimer);
      if (countdownRef.current) clearInterval(countdownRef.current);
      unlistenOutput.then(fn => fn());
      unlistenSshStatus?.then(fn => fn());
      containerRef.current?.removeEventListener("wheel", wheelHandler);
      ro.disconnect();
      invoke(closeCmd, { sessionId }).catch(console.error);
      term.dispose();
    };
  }, [sessionId, kind, hostId, startConnection]);

  useEffect(() => {
    const term = termRef.current;
    const fitAddon = fitAddonRef.current;
    if (!term || !fitAddon) return;
    if (term.options.fontSize === fontSize) return;

    term.options.fontSize = fontSize;
    const resizeCmd = kind === "ssh" ? "resize_ssh" : "resize_pty";
    requestAnimationFrame(() => {
      try { fitAddon.fit(); } catch {}
      invoke(resizeCmd, {
        sessionId,
        rows: term.rows,
        cols: term.cols,
      }).catch(console.error);
    });
  }, [fontSize, sessionId, kind]);

  useEffect(() => {
    if (isFocused && fitAddonRef.current && termRef.current) {
      const resizeCmd = kind === "ssh" ? "resize_ssh" : "resize_pty";
      requestAnimationFrame(() => {
        try { fitAddonRef.current?.fit(); } catch {}
        invoke(resizeCmd, {
          sessionId,
          rows: termRef.current?.rows,
          cols: termRef.current?.cols,
        }).catch(console.error);
        termRef.current?.focus();
      });
    }
  }, [isFocused, sessionId, kind]);

  useEffect(() => {
    if (isVisible && fitAddonRef.current && termRef.current) {
      const resizeCmd = kind === "ssh" ? "resize_ssh" : "resize_pty";
      requestAnimationFrame(() => {
        try { fitAddonRef.current?.fit(); } catch {}
        invoke(resizeCmd, {
          sessionId,
          rows: termRef.current?.rows,
          cols: termRef.current?.cols,
        }).catch(console.error);
      });
    }
  }, [isVisible, sessionId, kind]);

  return (
    <div style={{ width: "100%", height: "100%", position: "relative" }}>
      {/* Terminal is always mounted but hidden during SSH connection */}
      <div
        ref={containerRef}
        onContextMenu={(e) => {
          e.preventDefault();
          setCtxMenu({ x: e.clientX, y: e.clientY });
        }}
        style={{
          width: "100%",
          height: "100%",
          padding: "4px",
          boxSizing: "border-box",
          visibility: sshConnected ? "visible" : (kind === "ssh" ? "hidden" : "visible"),
          position: sshConnected ? "relative" : (kind === "ssh" ? "absolute" : "relative"),
        }}
      />
      {ctxMenu && (<>
        <div
          style={{ position: "fixed", inset: 0, zIndex: 9998 }}
          onClick={() => setCtxMenu(null)}
          onContextMenu={(e) => { e.preventDefault(); setCtxMenu(null); }}
        />
        <div ref={el => {
          if (!el) return;
          const rect = el.getBoundingClientRect();
          const maxX = window.innerWidth - rect.width - 4;
          const maxY = window.innerHeight - rect.height - 4;
          if (ctxMenu.x > maxX) el.style.left = `${maxX}px`;
          if (ctxMenu.y > maxY) el.style.top = `${maxY}px`;
        }} style={{
          position: "fixed", left: ctxMenu.x, top: ctxMenu.y,
          background: "#1a1f2e", border: "1px solid #2a3050", borderRadius: 6,
          padding: "4px 0", zIndex: 9999, minWidth: 160,
          boxShadow: "0 4px 12px rgba(0,0,0,0.5)",
        }}>
          <div
            onClick={handleCtxCopy}
            onMouseEnter={e => (e.currentTarget.style.background = "#2a3050")}
            onMouseLeave={e => (e.currentTarget.style.background = "transparent")}
            style={{ padding: "6px 14px", fontSize: 12, cursor: "pointer", color: "#e2e8f0" }}
          >Copy</div>
          <div
            onClick={handleCtxPaste}
            onMouseEnter={e => (e.currentTarget.style.background = "#2a3050")}
            onMouseLeave={e => (e.currentTarget.style.background = "transparent")}
            style={{ padding: "6px 14px", fontSize: 12, cursor: "pointer", color: "#e2e8f0" }}
          >Paste</div>
          <div style={{ height: 1, background: "#2a3050", margin: "4px 0" }} />
          <div
            onClick={handleCtxSelectAll}
            onMouseEnter={e => (e.currentTarget.style.background = "#2a3050")}
            onMouseLeave={e => (e.currentTarget.style.background = "transparent")}
            style={{ padding: "6px 14px", fontSize: 12, cursor: "pointer", color: "#e2e8f0" }}
          >Select All</div>
        </div>
      </>)}
      {toast && (
        <div style={{
          position: "absolute", bottom: 12, right: 12,
          background: "rgba(30, 35, 48, 0.9)", color: "#e2e8f0",
          fontSize: 11, padding: "4px 10px", borderRadius: 4,
          pointerEvents: "none", zIndex: 10,
          animation: "toast-fade 1.5s ease-in-out",
        }}>{toast}</div>
      )}
      {kind === "ssh" && (!sshConnected || sshDisconnected) && (
        <div style={{ position: "absolute", inset: 0, background: sshDisconnected ? "rgba(11, 13, 18, 0.85)" : undefined }}>
          <ConnectionScreen
            sessionId={sessionId}
            stages={sshDisconnected ? sshStages.filter(s => s.stage === "disconnected" || s.stage === "error") : sshStages}
            onClose={handleClose}
            onReconnect={handleReconnect}
            autoReconnect={autoReconnect}
            onAutoReconnectChange={handleAutoReconnectChange}
            countdown={countdown}
            retryAttempt={retryAttempt}
            retryLimit={reconnectRetryLimit === 0 ? 0 : reconnectRetryLimit}
            onCancelCountdown={handleCancelCountdown}
          />
        </div>
      )}
    </div>
  );
}

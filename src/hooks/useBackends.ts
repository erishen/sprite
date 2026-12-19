import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { getApiKeyFromKeychain } from "../utils/keychain";

export type BackendStatus = boolean | null; // null=检测中, true=在线, false=离线

export interface Backends {
  resolve: BackendStatus;
  spring: BackendStatus;
  harness: BackendStatus;
}

/** 全部在线时的探活节奏；任一后端失败后退避，最长 60s 一次。 */
const HEALTHY_INTERVAL_MS = 5_000;
const MAX_INTERVAL_MS = 60_000;

/**
 * 后端健康轮询（自适应 5s→60s）：resolve 用 health、spring 用模型列表可达性、harness 用 health。
 * - 窗口隐藏（收进托盘）时暂停请求，避免后台持续打后端日志；
 * - 任一后端失败就翻倍退避，恢复后重回 5s，避免对着别人的端口每秒打 404。
 */
export function useBackends(resolveBase: string, springBase: string, harnessBase: string): Backends {
  const [backends, setBackends] = useState<Backends>({
    resolve: null,
    spring: null,
    harness: null,
  });

  useEffect(() => {
    let alive = true;
    let timer: number | undefined;
    let delay = HEALTHY_INTERVAL_MS;

    const schedule = () => {
      if (!alive) return;
      timer = window.setTimeout(() => void check(), delay);
    };

    const check = async () => {
      const visible = await getCurrentWindow()
        .isVisible()
        .catch(() => true);
      if (!alive) return;
      if (!visible) {
        // 隐藏时不发请求，但仍按当前节奏回来复查可见性。
        schedule();
        return;
      }
      // spring_models 带认证头（Keychain 中 spring 的 API key，若有）
      const springToken = (await getApiKeyFromKeychain("spring")) ?? "";
      if (!alive) return;
      const [rh, sh, hh] = await Promise.allSettled([
        invoke<{ ok?: boolean }>("resolve_health", { base: resolveBase }),
        invoke<unknown[]>("spring_models", { base: springBase, token: springToken }),
        invoke<{ ok?: boolean }>("harness_health", { base: harnessBase }),
      ]);
      if (!alive) return;
      const next: Backends = {
        resolve: rh.status === "fulfilled" ? !!rh.value.ok : false,
        spring: sh.status === "fulfilled" && Array.isArray(sh.value) ? true : false,
        harness: hh.status === "fulfilled" ? !!hh.value.ok : false,
      };
      setBackends(next);
      const allUp = next.resolve && next.spring && next.harness;
      delay = allUp ? HEALTHY_INTERVAL_MS : Math.min(delay * 2, MAX_INTERVAL_MS);
      schedule();
    };

    void check();
    return () => {
      alive = false;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [resolveBase, springBase, harnessBase]);

  return backends;
}

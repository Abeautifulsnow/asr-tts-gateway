export type Unsubscribe = () => void;

/**
 * 极简类型化事件总线。
 *
 * 不用 Node 的 EventEmitter，是为了让同一个包在浏览器、Node、React Native 里都能用，
 * 不引入 `events` 这类 Node 内建依赖。
 */
export class Emitter<Events extends object> {
  private readonly listeners = new Map<keyof Events, Set<(payload: never) => void>>();

  on<K extends keyof Events>(event: K, listener: (payload: Events[K]) => void): Unsubscribe {
    let set = this.listeners.get(event);
    if (!set) {
      set = new Set();
      this.listeners.set(event, set);
    }
    set.add(listener as unknown as (payload: never) => void);
    return () => this.off(event, listener);
  }

  once<K extends keyof Events>(event: K, listener: (payload: Events[K]) => void): Unsubscribe {
    const unsubscribe = this.on(event, (payload) => {
      unsubscribe();
      listener(payload);
    });
    return unsubscribe;
  }

  off<K extends keyof Events>(event: K, listener: (payload: Events[K]) => void): void {
    this.listeners.get(event)?.delete(listener as unknown as (payload: never) => void);
  }

  protected emit<K extends keyof Events>(event: K, payload: Events[K]): void {
    const set = this.listeners.get(event);
    if (!set) return;
    // 复制一份，允许监听器内部取消订阅而不影响本次派发。
    for (const listener of [...set]) {
      (listener as unknown as (payload: Events[K]) => void)(payload);
    }
  }

  protected removeAllListeners(): void {
    this.listeners.clear();
  }
}

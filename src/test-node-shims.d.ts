// 测试在 Node 下运行（vitest），但 tsconfig 的 types 只含 vite/client、未引入 @types/node。
// 这里为 regression.test.ts 用到的 node:fs / node:path API 提供最小环境声明，避免 vue-tsc 报 TS2307。
declare module "node:fs" {
  export function readdirSync(dir: string): string[];
  export function readFileSync(file: string, encoding: "utf8"): string;
  export function statSync(path: string): { isDirectory(): boolean };
}

declare module "node:path" {
  export function join(...parts: string[]): string;
}

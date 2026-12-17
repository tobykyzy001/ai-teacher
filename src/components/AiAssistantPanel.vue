<template>
  <div class="assistant-panel">
    <n-card title="AI 领读" class="section">
      <template #header-extra>
        <n-button v-if="(session || explainText) && !reading" text size="small" @click="emit('start-reading')">
          重新领读
        </n-button>
      </template>
      <div v-if="reading && !explainText" class="center-box small-pad">
        <n-spin size="medium" />
        <span class="muted">AI 伴读正在为你领读本章…</span>
      </div>
      <template v-else>
        <n-alert v-if="readError" type="error" title="领读失败">
          <div>{{ readError }}</div>
          <n-button size="small" class="retry-btn" @click="emit('start-reading')">重试</n-button>
        </n-alert>
        <template v-if="session || explainText">
          <div class="md" v-html="explanationHtml"></div>
          <div v-if="reading" class="stream-hint muted small">AI 伴读正在领读本章…</div>
        </template>
        <div v-else-if="!readError" class="center-box small-pad">
          <span class="muted">让 AI 伴读带你通读整章，梳理脉络、划出重点</span>
          <n-button type="primary" @click="emit('start-reading')">开始领读</n-button>
        </div>
      </template>
    </n-card>

    <n-card title="答疑" class="section">
      <div class="ask-row">
        <n-input
          :value="question"
          type="textarea"
          :autosize="{ minRows: 1, maxRows: 4 }"
          placeholder="就本章内容向 AI 伴读提问…"
          :disabled="asking"
          @update:value="emit('update:question', $event)"
        />
        <n-button type="primary" :loading="asking" @mousedown="commitComposingInput" @click="emit('ask')">
          提问
        </n-button>
      </div>
      <div v-if="history.length > 0" class="qa-list">
        <div v-for="(qa, i) in history" :key="i" class="qa-item">
          <div class="qa-q"><span class="qa-tag">问</span>{{ qa.q }}</div>
          <div class="qa-a">
            <span class="qa-tag ai">答</span>
            <div class="qa-a-body">
              <div v-if="qa.html" class="md" v-html="qa.html"></div>
              <div v-else-if="!qa.error" class="qa-typing">
                <n-spin size="small" />
                <span class="muted small">AI 伴读正在思考…</span>
              </div>
              <div v-if="qa.error" class="qa-error small">提问失败：{{ qa.error }}</div>
            </div>
          </div>
        </div>
      </div>
    </n-card>
  </div>
</template>

<script setup lang="ts">
import { NAlert, NButton, NCard, NInput, NSpin } from "naive-ui";
import type { ReadingSession } from "../api";
import { commitComposingInput } from "../utils";

interface AssistantQA {
  q: string;
  rawText: string;
  html: string;
  error: string | null;
}

defineProps<{
  session: ReadingSession | null;
  reading: boolean;
  readError: string | null;
  explainText: string;
  explanationHtml: string;
  question: string;
  asking: boolean;
  history: AssistantQA[];
}>();

const emit = defineEmits<{
  "start-reading": [];
  ask: [];
  "update:question": [value: string];
}>();
</script>

<style scoped>
.section {
  margin-bottom: var(--space-5);
}

.retry-btn {
  margin-top: var(--space-2);
}

.stream-hint {
  margin-top: 10px;
}

.ask-row {
  display: flex;
  align-items: flex-start;
  gap: var(--space-3);
}

.ask-row .n-input {
  flex: 1;
}

.qa-list {
  margin-top: var(--space-2);
}

.qa-item {
  padding: var(--space-3) 0;
  border-bottom: 0.5px dashed var(--separator);
}

.qa-item:last-child {
  border-bottom: none;
}

.qa-q,
.qa-a {
  display: flex;
  align-items: flex-start;
  gap: 10px;
}

.qa-q {
  font-weight: 500;
  margin-bottom: var(--space-2);
}

.qa-a-body {
  flex: 1;
  min-width: 0;
}

.qa-typing {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}

.qa-error {
  color: var(--sys-red);
  white-space: pre-wrap;
}

.qa-tag {
  flex-shrink: 0;
  width: 20px;
  height: 20px;
  border-radius: 50%;
  font-size: var(--text-caption1);
  display: flex;
  align-items: center;
  justify-content: center;
  background: var(--fill-3);
  color: var(--label-2);
}

.qa-tag.ai {
  background: var(--accent-fill);
  color: var(--accent);
}

.md {
  font-size: var(--text-subhead);
  line-height: 1.8;
  word-break: break-word;
}

.md :deep(h3),
.md :deep(h1),
.md :deep(h2) {
  font-size: var(--text-headline);
  margin: 18px 0 8px;
}

.md :deep(h4) {
  font-size: var(--text-callout);
  margin: 14px 0 6px;
}

.md :deep(h5),
.md :deep(h6) {
  font-size: var(--text-subhead);
  margin: 12px 0 6px;
}

.md :deep(p) {
  margin: 8px 0;
  white-space: pre-wrap;
}

.md :deep(ul),
.md :deep(ol) {
  margin: 8px 0;
  padding-left: 22px;
}

.md :deep(li) {
  margin: 4px 0;
}

.md :deep(strong) {
  font-weight: 650;
}

.md :deep(code) {
  background: var(--fill-3);
  padding: 1px 6px;
  border-radius: 4px;
  font-size: 0.92em;
}

.md :deep(blockquote) {
  margin: 8px 0;
  padding: 2px 12px;
  border-left: 3px solid var(--separator-opaque);
  color: var(--label-2);
}

.md :deep(pre) {
  margin: 10px 0;
  padding: 10px 12px;
  background: var(--fill-4);
  border: 0.5px solid var(--separator);
  border-radius: 6px;
  overflow-x: auto;
  white-space: pre;
}

.md :deep(pre code) {
  background: none;
  padding: 0;
  font-size: var(--text-footnote);
  line-height: 1.6;
}

.md :deep(table) {
  border-collapse: collapse;
  margin: 10px 0;
  width: 100%;
  font-size: var(--text-footnote);
}

.md :deep(th),
.md :deep(td) {
  border: 0.5px solid var(--separator);
  padding: 6px 10px;
  text-align: left;
}

.md :deep(th) {
  background: var(--fill-4);
  font-weight: 600;
}

.md :deep(a) {
  color: var(--color-accent);
  text-decoration: none;
}

.md :deep(a:hover) {
  text-decoration: underline;
}

.md :deep(:first-child) {
  margin-top: 0;
}

.md :deep(:last-child) {
  margin-bottom: 0;
}
</style>

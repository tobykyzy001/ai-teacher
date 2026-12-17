<template>
  <div class="page">
    <div class="page-header today-header">
      <div>
        <h2 class="page-title">今日学习</h2>
        <div class="page-subtitle">完成到期复习，继续学习新单元</div>
      </div>
      <n-button class="btn-icon-circle" quaternary title="刷新" @click="refresh">
        <n-icon size="17"><RefreshOutline /></n-icon>
      </n-button>
    </div>

    <section v-if="plan" class="hero-card card">
      <div class="ring" :style="{ '--pct': progressPct }">
        <span class="ring-num">{{ plan.reviewed_today }}/{{ plan.due_total }}</span>
      </div>
      <div class="hero-text">
        <div class="hero-line">今日已复习 {{ plan.reviewed_today }}/{{ plan.due_total }}</div>
        <div class="muted small">连续学习 {{ plan.streak_days }} 天</div>
      </div>
    </section>

    <div v-if="loading && !plan" class="center-box">
      <n-spin size="large" />
    </div>

    <n-empty v-else-if="error" description="加载今日任务失败">
      <div class="muted small empty-extra">{{ error }}</div>
      <n-button class="btn-tinted" @click="refresh">重试</n-button>
    </n-empty>

    <template v-else-if="plan">
      <section v-if="plan.goals.length" class="section goal-section">
        <div class="section-head">
          <h3 class="section-title">阅读目标</h3>
          <span class="muted small">到期复习独立计算，不受目标配额限制</span>
        </div>
        <n-card v-for="goal in plan.goals" :key="goal.book_id" class="goal-card" size="small">
          <div class="goal-heading">
            <strong>《{{ goal.book_title }}》</strong>
            <n-tag size="small" :type="goal.completed_today >= goal.daily_target ? 'success' : 'warning'" :bordered="false">
              {{ goal.daily_target === 0 ? '目标已完成' : `${goal.completed_today}/${goal.daily_target} 小节` }}
            </n-tag>
          </div>
          <div class="muted small goal-summary">{{ goal.weeks }} 周计划 · 剩 {{ goal.days_left }} 天 · 全书剩余 {{ goal.remaining_units }} 小节</div>
          <n-text v-if="goal.today_units.length === 0" class="muted small">今天的阅读配额已完成，也可自行继续学习。</n-text>
          <div v-else class="goal-units">
            <div v-for="unit in goal.today_units" :key="unit.id" class="goal-unit-row">
              <span>{{ unit.title }}</span>
              <n-button size="small" class="btn-tinted" @click="router.push(`/reading/${unit.id}`)">继续阅读</n-button>
            </div>
          </div>
          <n-button text class="goal-settings" @click="router.push(`/books/${goal.book_id}`)">调整或管理目标 →</n-button>
        </n-card>
      </section>
      <n-empty
        v-if="plan.due_reviews.length === 0 && plan.next_units.length === 0 && plan.goals.length === 0"
        description="今天没有任务，去书架导入一本书吧。"
      >
        <n-button type="primary" @click="router.push('/library')">去书架</n-button>
      </n-empty>

      <section v-if="plan.due_reviews.length > 0" class="section">
        <div class="section-head">
          <h3 class="section-title">今日复习</h3>
          <n-tag type="warning" size="small" round>{{ plan.due_reviews.length }}</n-tag>
        </div>
        <n-list bordered>
          <n-list-item v-for="item in plan.due_reviews" :key="item.id">
            <div class="row">
              <div class="row-main">
                <div class="row-title">{{ item.knowledge_point }}</div>
                <div class="muted small">来自《{{ item.book_title }}》{{ item.unit_title }}</div>
              </div>
              <div class="row-side">
                <n-tag size="small" :bordered="false">到期日：{{ item.due_date }}</n-tag>
                <n-button class="btn-tinted" size="small" @click="beginReview(item)">开始复习</n-button>
              </div>
            </div>
          </n-list-item>
        </n-list>
      </section>

      <section v-if="plan.next_units.length > 0" class="section">
        <div class="section-head">
          <h3 class="section-title">继续学习</h3>
        </div>
        <n-list bordered>
          <n-list-item v-for="s in plan.next_units" :key="s.unit.id">
            <div class="row">
              <div class="row-main">
                <div class="muted small">《{{ s.book_title }}》下一单元</div>
                <div class="row-title">{{ s.unit.title }}</div>
              </div>
              <div class="row-side">
                <n-button class="btn-tinted" size="small" @click="router.push(`/reading/${s.unit.id}`)">
                  开始学习
                </n-button>
              </div>
            </div>
          </n-list-item>
        </n-list>
      </section>
    </template>

    <n-modal
      v-model:show="reviewShow"
      preset="card"
      title="复习"
      :style="{ width: '560px', maxWidth: '92vw' }"
      :mask-closable="!busy"
      :close-on-esc="!busy"
    >
      <div v-if="taskLoading" class="center-box small-pad">
        <n-spin size="medium" />
        <span class="muted">正在加载复习内容…</span>
      </div>

      <template v-else-if="taskError">
        <n-alert type="error" title="加载复习内容失败">{{ taskError }}</n-alert>
        <div class="review-actions">
          <n-button size="small" @click="retryTask">重试</n-button>
          <n-button size="small" quaternary @click="reviewShow = false">关闭</n-button>
        </div>
      </template>

      <template v-else-if="task">
        <div class="muted small review-source">
          来自《{{ task.item.book_title }}》{{ task.item.unit_title }} · 到期日 {{ task.item.due_date }}
        </div>

        <template v-if="task.question">
          <div class="kp-line">
            <n-tag type="info" size="small" :bordered="false">
              考点：{{ task.item.knowledge_point }}
            </n-tag>
          </div>
          <div class="q-stem">{{ task.question.stem }}</div>
          <n-radio-group
            v-if="task.question.qtype === 'mcq'"
            v-model:value="answer"
            class="q-options"
            :disabled="result !== null"
          >
            <n-radio v-for="(opt, i) in task.question.options" :key="i" :value="opt" :label="opt" />
          </n-radio-group>
          <n-input
            v-else
            v-model:value="answer"
            type="textarea"
            :rows="3"
            placeholder="请输入你的答案…"
            :disabled="result !== null"
          />

          <n-alert
            v-if="result"
            class="q-result"
            :type="result.correct ? 'success' : 'error'"
            :title="result.correct ? '回答正确' : '回答错误'"
          >
            <div v-if="result.reference_answer" class="q-line">
              <b>参考答案：</b>{{ result.reference_answer }}
            </div>
            <div v-if="result.explanation" class="q-line q-explanation">{{ result.explanation }}</div>
          </n-alert>

          <div class="review-actions">
            <n-button
              v-if="result === null"
              type="primary"
              :loading="grading"
              @mousedown="commitComposingInput"
              @click="onGrade"
            >
              提交答案
            </n-button>
            <n-button v-else type="primary" :loading="finishing" @click="onContinue">继续</n-button>
          </div>
        </template>

        <template v-else>
          <div class="kp-big">{{ task.item.knowledge_point }}</div>
          <div class="kp-hint muted">你还记得这个知识点吗？</div>
          <div class="review-actions center">
            <n-button type="error" ghost :loading="finishing" @click="finishItem(false)">
              没记住
            </n-button>
            <n-button type="primary" :loading="finishing" @click="finishItem(true)">记住了</n-button>
          </div>
        </template>
      </template>
    </n-modal>
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { useRouter } from "vue-router";
import { RefreshOutline } from "@vicons/ionicons5";
import {
  NAlert,
  NButton,
  NCard,
  NText,
  NEmpty,
  NIcon,
  NInput,
  NList,
  NListItem,
  NModal,
  NRadio,
  NRadioGroup,
  NSpin,
  NTag,
  useMessage,
} from "naive-ui";
import {
  api,
  type GradeResult,
  type ReviewItem,
  type ReviewTask,
  type TodayPlan,
} from "../api";
import { commitComposingInput, errText } from "../utils";

const router = useRouter();
const message = useMessage();

const plan = ref<TodayPlan | null>(null);
const loading = ref(false);
const error = ref<string | null>(null);

const progressPct = computed(() => {
  const p = plan.value;
  if (!p) return 0;
  return p.due_total > 0
    ? Math.min(100, Math.round((p.reviewed_today / p.due_total) * 100))
    : 100;
});

const reviewShow = ref(false);
const taskLoading = ref(false);
const taskError = ref<string | null>(null);
const task = ref<ReviewTask | null>(null);
const currentItemId = ref<number | null>(null);
const answer = ref("");
const grading = ref(false);
const result = ref<GradeResult | null>(null);
const finishing = ref(false);

const busy = computed(() => taskLoading.value || grading.value || finishing.value);

async function refresh(): Promise<void> {
  loading.value = true;
  error.value = null;
  try {
    plan.value = await api.getToday();
  } catch (e) {
    error.value = errText(e);
    message.error(`加载今日任务失败：${error.value}`);
  } finally {
    loading.value = false;
  }
}

onMounted(refresh);

function beginReview(item: ReviewItem): void {
  currentItemId.value = item.id;
  reviewShow.value = true;
  void loadTask(item.id);
}

async function loadTask(itemId: number): Promise<void> {
  task.value = null;
  result.value = null;
  answer.value = "";
  taskError.value = null;
  taskLoading.value = true;
  try {
    task.value = await api.startReview(itemId);
  } catch (e) {
    taskError.value = errText(e);
  } finally {
    taskLoading.value = false;
  }
}

function retryTask(): void {
  if (currentItemId.value != null) void loadTask(currentItemId.value);
}

async function onGrade(): Promise<void> {
  const q = task.value?.question;
  const item = task.value?.item;
  if (!q || !item || grading.value || result.value !== null) return;
  if (!answer.value.trim()) {
    message.warning("请先输入答案");
    return;
  }
  grading.value = true;
  try {
    // 判分时立即完成复习调度：直接 ESC / 关蒙层也不会留下只判分未调度的状态。
    const grade = await api.submitAnswer(q.id, answer.value);
    await api.submitReview(item.id, grade.correct);
    result.value = grade;
    try {
      plan.value = await api.getToday();
    } catch (e) {
      message.warning(`复习结果已保存，但列表刷新失败：${errText(e)}`);
    }
  } catch (e) {
    message.error(`提交复习结果失败：${errText(e)}`);
  } finally {
    grading.value = false;
  }
}

function onContinue(): void {
  if (!result.value) return;
  const p = plan.value;
  const currentId = currentItemId.value;
  const remaining = p?.due_reviews.filter((r) => r.id !== currentId) ?? [];
  if (remaining.length > 0) {
    void loadNextReview(remaining[0].id);
  } else {
    reviewShow.value = false;
    if (p?.due_reviews.length === 0) message.success("复习完成，今日复习已全部完成！");
  }
}

async function loadNextReview(itemId: number): Promise<void> {
  finishing.value = true;
  try {
    await loadTask(itemId);
  } finally {
    finishing.value = false;
  }
}

async function finishItem(passed: boolean): Promise<void> {
  const item = task.value?.item;
  if (!item || finishing.value) return;
  finishing.value = true;
  try {
    await api.submitReview(item.id, passed);
  } catch (e) {
    message.error(`提交复习结果失败：${errText(e)}`);
    finishing.value = false;
    return;
  }
  try {
    const p = await api.getToday();
    plan.value = p;
    const remaining = p.due_reviews.filter((r) => r.id !== item.id);
    if (remaining.length > 0) {
      await loadTask(remaining[0].id);
    } else {
      reviewShow.value = false;
      if (p.due_reviews.length === 0) {
        message.success("复习完成，今日复习已全部完成！");
      }
    }
  } catch (e) {
    message.error(`刷新今日任务失败：${errText(e)}`);
    reviewShow.value = false;
  } finally {
    finishing.value = false;
  }
}
</script>

<style scoped>
/* 页头：窄屏也保持标题与刷新同行（通用 page-header 在 ≤820px 会改纵向堆叠，本页覆盖回来） */
.today-header {
  flex-direction: row;
  align-items: flex-start;
}

/* 进度英雄卡：苹果「今日」范式的玻璃大卡 + 环形进度 */
.hero-card {
  display: flex;
  align-items: center;
  gap: var(--space-4);
  padding: var(--space-4);
  margin: 2px 0 var(--space-6);
}

.ring {
  --pct: 0;
  position: relative;
  width: 58px;
  height: 58px;
  border-radius: 50%;
  flex-shrink: 0;
  background: conic-gradient(var(--accent) calc(var(--pct) * 1%), var(--fill-3) 0);
  display: flex;
  align-items: center;
  justify-content: center;
}

.ring::before {
  content: "";
  position: absolute;
  inset: 7px;
  border-radius: 50%;
  background: var(--bg-grouped-2);
}

.ring-num {
  position: relative;
  font-size: var(--text-footnote);
  font-weight: 700;
  color: var(--accent);
  letter-spacing: -0.01em;
}

.hero-line {
  font-size: var(--text-headline);
  font-weight: 600;
  margin-bottom: 2px;
}

.section {
  margin-bottom: var(--space-6);
}

.section-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-bottom: var(--space-3);
}

.section-title {
  margin: 0;
  font-size: var(--text-callout);
  font-weight: 600;
}

.row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-4);
}

.row-main {
  min-width: 0;
  flex: 1;
}

.row-title {
  font-weight: 600;
  font-size: var(--text-subhead);
  margin-bottom: var(--space-1);
  line-height: 1.6;
}

.row-side {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-shrink: 0;
}

@media (max-width: 820px) {
  .row {
    flex-direction: column;
    align-items: stretch;
    gap: var(--space-2);
  }

  .row-side {
    justify-content: space-between;
  }
}

.goal-section {
  margin-top: var(--space-2);
}

.goal-card + .goal-card {
  margin-top: var(--space-3);
}

.goal-heading {
  display: flex;
  justify-content: space-between;
  gap: var(--space-3);
  align-items: center;
}

.goal-summary {
  margin-top: var(--space-2);
  line-height: 1.75;
}

.goal-unit-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3);
  padding-top: var(--space-3);
  margin-top: var(--space-3);
  border-top: 1px solid var(--separator);
}

.goal-settings {
  margin-top: var(--space-3);
}

@media (max-width: 820px) {
  .goal-unit-row {
    flex-direction: column;
    align-items: stretch;
    gap: var(--space-2);
  }
}

.review-source {
  margin-bottom: var(--space-4);
}

.kp-line {
  margin-bottom: var(--space-3);
}

.q-stem {
  font-size: var(--text-callout);
  font-weight: 600;
  line-height: 1.7;
  margin-bottom: var(--space-4);
  white-space: pre-wrap;
}

.q-options {
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.q-result {
  margin-top: var(--space-4);
}

.q-line {
  white-space: pre-wrap;
}

.q-explanation {
  margin-top: 6px;
}

.review-actions {
  display: flex;
  justify-content: flex-end;
  gap: var(--space-3);
  margin-top: var(--space-5);
}

.review-actions.center {
  justify-content: center;
}

.kp-big {
  font-size: var(--text-title2);
  font-weight: 700;
  text-align: center;
  padding: 28px 8px 8px;
  line-height: 1.6;
}

.kp-hint {
  text-align: center;
}
</style>

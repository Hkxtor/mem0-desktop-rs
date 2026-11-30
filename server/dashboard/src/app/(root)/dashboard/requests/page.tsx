"use client";

import { useState } from "react";
import Link from "next/link";
import { format, formatDistanceToNow } from "date-fns";
import { zhCN } from "date-fns/locale";
import { RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Badge } from "@/components/ui/badge";
import { DataTable } from "@/components/shared/data-table";
import { TableSkeleton } from "@/components/shared/table-skeleton";
import { EmptyState } from "@/components/self-hosted/empty-state";
import { api } from "@/utils/api";
import { REQUEST_ENDPOINTS } from "@/utils/api-endpoints";
import { useApiQuery } from "@/hooks/use-api-query";
import { ApiRequestLog, RequestStages } from "@/types/api";

type RequestLog = {
  id: string;
  createdAt: string;
  operation: string;
  detail: string;
  results: number | null;
  statusCode: number;
  latencyMs: number;
  reason: string | null;
  /** What kind of upstream failure caused the empty result. `reason` says which step failed;
   *  this says what to do about it. Null when there was no upstream failure at all. */
  errorKind: string | null;
  /** The stashed add behind this row, when its input was kept for a retry. */
  failedAddId: number | null;
  /** What the operation stored or found, abbreviated, for the row's expand. */
  resultSummary: RequestResultSummary | null;
  /** Where the time went, when the operation recorded stage timings. */
  stages: RequestStages | null;
};

/** One entry of a row's abbreviated result. */
type RequestResultItem = {
  id?: string;
  memory?: string;
  score?: number;
};

/** The rest of the payload the row's expand renders, beyond the five columns. */
type RequestResultSummary = {
  items: RequestResultItem[];
  total: number;
  truncated: boolean;
};

/// Why an operation that succeeded produced nothing. The provider's own message lives in
/// the application log, not in this column: a database field is not a place to store prose
/// the UI would have to translate.
const REASON_LABELS: Record<string, string> = {
  no_memories: "未抽出",
  provider_error: "模型调用失败",
  unparsed_answer: "回答无法解析",
  embed_failed: "嵌入失败",
  add_failed: "添加失败",
};

const REASON_HINTS: Record<string, string> = {
  no_memories: "模型看过这条消息，但没有发现值得记住的内容。",
  provider_error: "模型调用失败，抽取被跳过。详情见「日志」页的应用日志。",
  unparsed_answer:
    "模型的回答不是完整的 JSON——常见原因是回答在输出长度上限处被截断。日志页会写明是截断还是格式错误，以及回答的结尾。",
  embed_failed:
    "记忆取到了，但有几条拿不到向量，因此没有存下。原文已暂存，可在「记忆」页重试。",
  add_failed: "存储环节出错，什么都没写进去。原文已暂存，可在「记忆」页重试。",
};

/// Why the provider refused, and what the operator can do about it. Keyed by `error_kind`, which
/// the server derives from the upstream HTTP status — a quota that will pass, a key that never
/// will, a model name that is a typo, and an outage that is not this side's problem all read as
/// "模型调用失败" without this.
const KIND_LABELS: Record<string, string> = {
  rate_limited: "上游限速",
  auth_failed: "密钥被拒",
  model_not_found: "模型不存在",
  upstream_error: "上游故障",
  network_error: "连不上上游",
};

const KIND_HINTS: Record<string, string> = {
  rate_limited:
    "上游把这个密钥的配额用完了。等一会儿再试，或在「配置」页给这一段多填几把密钥——填了多把时，限速会自动换下一把重试。",
  auth_failed:
    "上游拒绝了这个密钥：可能填错、已被吊销，或没有这个模型的权限。到「配置」页检查这一段的 API 密钥。",
  model_not_found:
    "上游没有这个模型，通常是模型名拼错或该账号没有开通。到「配置」页核对模型名与 Base URL。",
  upstream_error:
    "上游服务自己出错了，本地配置没有问题。稍后重试即可；原文已暂存，可在「记忆」页重试。",
  network_error:
    "没能连上上游：检查网络、代理和 Base URL 是否可达。原文已暂存，可在「记忆」页重试。",
};

const SCAN_REASON_LABELS: Record<string, string> = {
  knn_page_short: "KNN 候选不足",
};

const SCAN_REASON_HINTS: Record<string, string> = {
  knn_page_short: "KNN 返回的候选数量不足，因此使用全表距离计算补齐结果。",
};

const REQUEST_LOG_LIMIT = 200;
const PAGE_SIZE = 20;

const getStatusClassName = (statusCode: number) => {
  if (statusCode >= 500) {
    return "border-rose-200 bg-rose-50 text-rose-700 dark:border-rose-900/40 dark:bg-rose-950/40 dark:text-rose-300";
  }

  if (statusCode >= 400) {
    return "border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-900/40 dark:bg-amber-950/40 dark:text-amber-300";
  }

  return "border-emerald-200 bg-emerald-50 text-emerald-700 dark:border-emerald-900/40 dark:bg-emerald-950/40 dark:text-emerald-300";
};

const getOperationClassName = (operation: string) => {
  switch (operation.toUpperCase()) {
    case "ADD":
      return "border-emerald-200 bg-emerald-50 text-emerald-700 dark:border-emerald-900/40 dark:bg-emerald-950/40 dark:text-emerald-300";
    case "SEARCH":
      return "border-sky-200 bg-sky-50 text-sky-700 dark:border-sky-900/40 dark:bg-sky-950/40 dark:text-sky-300";
    case "UPDATE":
      return "border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-900/40 dark:bg-amber-950/40 dark:text-amber-300";
    case "DELETE":
    case "DELETE_ALL":
    case "RESET":
      return "border-rose-200 bg-rose-50 text-rose-700 dark:border-rose-900/40 dark:bg-rose-950/40 dark:text-rose-300";
    default:
      return "border-memBorder-primary bg-surface-default-secondary text-onSurface-default-secondary";
  }
};

const normalizeLog = (entry: ApiRequestLog): RequestLog => {
  // This build reports memory operations. A backend that only reports HTTP traffic
  // (method/path) is still rendered rather than showing three empty columns.
  const isMemoryOperation = typeof entry.operation === "string";
  return {
    id: entry.id,
    createdAt: entry.created_at,
    operation: isMemoryOperation
      ? entry.operation!
      : `${entry.method ?? ""} ${entry.path ?? ""}`.trim(),
    detail: isMemoryOperation ? (entry.detail ?? "") : "",
    results: entry.results ?? null,
    statusCode: entry.status_code,
    latencyMs: entry.latency_ms,
    reason: entry.reason ?? null,
    errorKind: entry.error_kind ?? null,
    failedAddId: entry.failed_add_id ?? null,
    resultSummary: entry.result_summary ?? null,
    stages: entry.stages ?? null,
  };
};

type StageKey =
  | "llm_ms"
  | "embed_ms"
  | "classify_ms"
  | "lock_wait_ms"
  | "knn_ms"
  | "exact_scan_ms"
  | "fts_ms"
  | "other_ms";

const SEARCH_STAGE_KEYS: StageKey[] = [
  "lock_wait_ms",
  "knn_ms",
  "fts_ms",
  "exact_scan_ms",
];

/// The labels of the stages, in the order they run, with the colour of their bar. `other` is
/// what remains after all of the measured stages have been deducted.
const STAGES: { key: StageKey; label: string; bar: string }[] = [
  { key: "llm_ms", label: "模型抽取", bar: "bg-emerald-500" },
  { key: "embed_ms", label: "嵌入", bar: "bg-sky-500" },
  { key: "classify_ms", label: "分类", bar: "bg-violet-500" },
  { key: "lock_wait_ms", label: "等锁", bar: "bg-amber-500" },
  { key: "knn_ms", label: "向量检索", bar: "bg-cyan-500" },
  { key: "exact_scan_ms", label: "全表回退", bar: "bg-rose-500" },
  { key: "fts_ms", label: "关键词检索", bar: "bg-indigo-500" },
  { key: "other_ms", label: "其他", bar: "bg-neutral-400" },
];

function ExactScanStatus({ stages }: { stages: RequestStages }) {
  if (stages.exact_scan === true) {
    const reason = stages.exact_scan_reason;
    const label = reason
      ? (SCAN_REASON_LABELS[reason] ?? reason)
      : "未记录原因";
    return (
      <Badge
        variant="outline"
        data-testid="exact-scan-status"
        className="border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-900/40 dark:bg-amber-950/40 dark:text-amber-300"
        title={reason ? (SCAN_REASON_HINTS[reason] ?? reason) : undefined}
      >
        全表回退 · {label}
      </Badge>
    );
  }

  return (
    <p
      className="text-xs text-onSurface-default-tertiary"
      data-testid="exact-scan-status"
    >
      {stages.exact_scan === false ? "未触发全表回退" : "全表回退：未记录"}
    </p>
  );
}

/// The substages `knn_ms` was split into. Deliberately outside `StageKey`: they add up to one bar
/// of the stacked breakdown, so treating them as bars of their own would count vector search twice.
const KNN_SUBSTAGE_KEYS = [
  "knn_prepare_ms",
  "knn_query_ms",
  "knn_row_read_ms",
] as const;

const KNN_SUBSTAGE_LABELS: Record<(typeof KNN_SUBSTAGE_KEYS)[number], string> =
  {
    knn_prepare_ms: "准备",
    knn_query_ms: "查询执行",
    knn_row_read_ms: "行读取与解析",
  };

const KNN_SUBSTAGE_HINTS: Record<(typeof KNN_SUBSTAGE_KEYS)[number], string> = {
  knn_prepare_ms: "编译过滤条件、拼 SQL、prepare 语句。",
  knn_query_ms: "发起查询并逐行推进游标，含持锁后的 SQLite 等待。",
  knn_row_read_ms: "取列、解析 payload JSON、构造结果。",
};

/// Diagnostics and counts are nullable by design, so their *presence* is what is checked: an
/// absent key is a row older than this release, a null value is a newer row that recorded nothing.
const KNN_DETAIL_KEYS = [
  "knn_candidate_rows",
  "knn_filtered_candidate_rows",
  "knn_diagnostics_ms",
  "collection_rows",
  "knn_query_plan",
] as const;

const hasStage = (stages: RequestStages, key: keyof RequestStages) =>
  Object.prototype.hasOwnProperty.call(stages, key);

/// `0` is a real answer here, so only a missing or null value may read as "not recorded".
const formatMs = (value: number | null | undefined) =>
  typeof value === "number" ? `${Math.round(value)} ms` : "未记录";

const formatCount = (value: number | null | undefined) =>
  typeof value === "number" ? String(value) : "未记录";

/// The vector search opened up: which part of `knn_ms` dominated, how many candidates the KNN page
/// held, and — for a page slow enough to be diagnosed — the collection size and SQLite plan.
///
/// Everything here is a breakdown of `knn_ms` or work billed to "other"; nothing is added to the
/// stacked bar above it.
function KnnSearchDetails({ stages }: { stages: RequestStages }) {
  const hasSubstages = KNN_SUBSTAGE_KEYS.some(
    (key) => typeof stages[key] === "number",
  );
  if (!hasSubstages && !KNN_DETAIL_KEYS.some((key) => hasStage(stages, key))) {
    return (
      <p
        className="text-xs text-onSurface-default-tertiary"
        data-testid="knn-detail-note"
      >
        KNN 明细：未记录
      </p>
    );
  }

  const diagnostics = stages.knn_diagnostics_ms;
  const plan = stages.knn_query_plan;
  return (
    <div
      className="space-y-2.5 rounded-lg border border-memBorder-primary bg-surface-default-secondary/50 p-3"
      data-testid="knn-detail"
    >
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
        <span className="text-xs font-medium text-onSurface-default-primary">
          向量检索明细
        </span>
        <span className="text-[11px] text-onSurface-default-tertiary">
          以下三段相加即上方的「向量检索」
        </span>
      </div>
      <div className="flex flex-wrap items-baseline gap-x-5 gap-y-1.5 text-xs">
        {KNN_SUBSTAGE_KEYS.map((key) => (
          <span
            key={key}
            className="inline-flex items-baseline gap-1.5"
            title={KNN_SUBSTAGE_HINTS[key]}
          >
            <span className="cursor-help text-onSurface-default-secondary">
              {KNN_SUBSTAGE_LABELS[key]}
            </span>
            <span
              className="font-medium tabular-nums text-onSurface-default-primary"
              data-testid={`knn-substage-${key}`}
            >
              {formatMs(stages[key])}
            </span>
          </span>
        ))}
      </div>
      <div className="flex flex-wrap items-baseline gap-x-5 gap-y-1.5 text-xs">
        <span className="inline-flex items-baseline gap-1.5">
          <span
            className="cursor-help text-onSurface-default-secondary"
            title="KNN 页在范围预过滤之后的候选数，不是记忆总数；外层过滤后没有结果行时无从记录。"
          >
            原始候选
          </span>
          <span
            className="font-medium tabular-nums text-onSurface-default-primary"
            data-testid="knn-candidate-rows"
          >
            {formatCount(stages.knn_candidate_rows)}
          </span>
        </span>
        <span className="inline-flex items-baseline gap-1.5">
          <span
            className="cursor-help text-onSurface-default-secondary"
            title="外层过滤与条数上限之后剩下的 KNN 页行数，触发全表回退时不等于最终返回数。"
          >
            过滤后候选
          </span>
          <span
            className="font-medium tabular-nums text-onSurface-default-primary"
            data-testid="knn-filtered-candidate-rows"
          >
            {formatCount(stages.knn_filtered_candidate_rows)}
          </span>
        </span>
      </div>
      <div className="space-y-1.5 border-t border-memBorder-primary pt-2.5">
        <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 text-xs">
          <span className="text-onSurface-default-secondary">慢查询诊断</span>
          {typeof diagnostics === "number" ? (
            <Badge
              variant="outline"
              data-testid="knn-diagnostics-status"
              className="border-amber-200 bg-amber-50 text-amber-700 dark:border-amber-900/40 dark:bg-amber-950/40 dark:text-amber-300"
            >
              已记录 · {Math.round(diagnostics)} ms
            </Badge>
          ) : (
            <span
              className="text-onSurface-default-tertiary"
              data-testid="knn-diagnostics-status"
            >
              未记录
            </span>
          )}
          <span className="text-[11px] text-onSurface-default-tertiary">
            诊断耗时另列，已从「其他」中扣除
          </span>
        </div>
        <div className="flex flex-wrap items-baseline gap-x-5 gap-y-1.5 text-xs">
          <span className="inline-flex items-baseline gap-1.5">
            <span className="text-onSurface-default-secondary">
              collection 行数
            </span>
            <span
              className="font-medium tabular-nums text-onSurface-default-primary"
              data-testid="collection-rows"
            >
              {formatCount(stages.collection_rows)}
            </span>
          </span>
        </div>
        <div className="space-y-1">
          <div className="text-xs text-onSurface-default-secondary">
            查询计划
          </div>
          {typeof plan === "string" && plan.trim().length > 0 ? (
            <pre
              className="max-h-40 overflow-y-auto whitespace-pre-wrap break-words rounded border border-memBorder-primary bg-surface-default-primary px-2 py-1.5 font-mono text-[11px] leading-relaxed text-onSurface-default-secondary"
              data-testid="knn-query-plan"
            >
              {plan}
            </pre>
          ) : (
            <p
              className="text-xs text-onSurface-default-tertiary"
              data-testid="knn-query-plan"
            >
              未记录
            </p>
          )}
        </div>
      </div>
    </div>
  );
}

/// Where the operation's time went, as one stacked bar plus a line per stage.
///
/// The total is already a column; this answers the question the total cannot — an add that took
/// eight seconds is a different problem depending on whether the model, the embedder or the
/// classifier held it up.
function StageBreakdown({
  stages,
  total,
  operation,
}: {
  stages: RequestStages;
  total: number;
  operation: string;
}) {
  const showSearchStages =
    operation.toUpperCase() === "SEARCH" &&
    SEARCH_STAGE_KEYS.some((key) => typeof stages[key] === "number");
  const visibleStages = showSearchStages
    ? STAGES
    : STAGES.filter((stage) => !SEARCH_STAGE_KEYS.includes(stage.key));
  const sum = visibleStages.reduce(
    (acc, stage) => acc + (stages[stage.key] ?? 0),
    0,
  );
  // Percentages of the measured time, not of the wall clock: the stages are a breakdown of what
  // was measured, and the two differ by the bookkeeping around them.
  const scale = sum > 0 ? sum : 1;
  return (
    <div className="space-y-2" data-testid="stage-breakdown">
      <div className="flex items-center justify-between text-xs text-onSurface-default-secondary">
        <span>耗时分布</span>
        <span className="tabular-nums">{Math.round(total)} ms</span>
      </div>
      <div className="flex h-2 w-full overflow-hidden rounded-full bg-surface-default-secondary">
        {visibleStages.map((stage) => {
          const ms = stages[stage.key] ?? 0;
          if (ms <= 0) return null;
          return (
            <div
              key={stage.key}
              className={stage.bar}
              style={{ width: `${(ms / scale) * 100}%` }}
              title={`${stage.label} ${Math.round(ms)} ms`}
            />
          );
        })}
      </div>
      <div className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-onSurface-default-secondary">
        {visibleStages.map((stage) => (
          <span
            key={stage.key}
            className="flex items-center gap-1.5"
            title={
              stage.key === "other_ms" ? "扣除以上各段后的剩余" : undefined
            }
          >
            <span className={`size-2 rounded-full ${stage.bar}`} />
            {stage.label}
            <span
              className="tabular-nums text-onSurface-default-primary"
              data-testid={`stage-${stage.key}`}
            >
              {Math.round(stages[stage.key] ?? 0)} ms
            </span>
          </span>
        ))}
      </div>
      {showSearchStages && (
        <div className="space-y-1">
          <p
            className="text-xs text-onSurface-default-tertiary"
            data-testid="search-stage-note"
          >
            等锁 / 向量检索 / 全表回退 / 关键词检索
            已从「其他」中拆出，各段互不重叠。
          </p>
          <ExactScanStatus stages={stages} />
          <KnnSearchDetails stages={stages} />
        </div>
      )}
    </div>
  );
}

/// The row's expand: what it stored or found, then where its time went.
///
/// A bulk `IMPORT` deliberately has no detail: the row already states how many memories went in,
/// and twenty abbreviated ones say less than that number does.
function RequestDetail({ row }: { row: RequestLog }) {
  const summary = row.resultSummary;
  return (
    <div className="space-y-4 px-4 py-3" data-testid="request-detail">
      {summary && summary.items.length > 0 && (
        <div className="space-y-1.5">
          <div className="text-xs text-onSurface-default-secondary">
            结果明细
            {summary.truncated && (
              <span className="ml-2 text-onSurface-default-tertiary">
                前 {summary.items.length} 条 / 共 {summary.total} 条
              </span>
            )}
          </div>
          <ul className="max-h-56 space-y-1 overflow-y-auto pr-1">
            {summary.items.map((item, index) => (
              <li
                key={item.id ?? index}
                data-testid="detail-item"
                className="flex items-start gap-2 text-xs leading-relaxed"
              >
                <span className="shrink-0 text-onSurface-default-tertiary tabular-nums">
                  {index + 1}.
                </span>
                <span className="min-w-0 flex-1 break-words text-onSurface-default-primary">
                  {item.memory || item.id || "--"}
                </span>
                {typeof item.score === "number" && (
                  <span
                    className="shrink-0 rounded border border-memBorder-primary px-1.5 tabular-nums text-onSurface-default-secondary"
                    title="相似度"
                  >
                    {item.score.toFixed(3)}
                  </span>
                )}
                {item.id && (
                  <Link
                    href={`/dashboard/memories?memory=${encodeURIComponent(item.id)}`}
                    className="shrink-0 text-sky-600 hover:underline dark:text-sky-400"
                  >
                    查看
                  </Link>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}
      {!summary && row.operation.toUpperCase() !== "IMPORT" && (
        <p className="text-xs text-onSurface-default-tertiary">
          这次操作没有可列出的明细。
        </p>
      )}
      {row.stages ? (
        <StageBreakdown
          stages={row.stages}
          total={row.latencyMs}
          operation={row.operation}
        />
      ) : (
        <p className="text-xs text-onSurface-default-tertiary">
          这次操作没有记录分阶段耗时。
        </p>
      )}
    </div>
  );
}

export default function RequestsPage() {
  const [lastUpdated, setLastUpdated] = useState<string | null>(null);
  const [page, setPage] = useState(0);
  // One row at a time: the table is five columns tall, and several open rows turn it into a
  // scrolling puzzle.
  const [expandedId, setExpandedId] = useState<string | null>(null);

  const {
    data: logs = [],
    isLoading,
    error,
    refetch,
  } = useApiQuery<RequestLog[]>(
    async () => {
      const res = await api.get<ApiRequestLog[]>(REQUEST_ENDPOINTS.BASE, {
        params: { limit: REQUEST_LOG_LIMIT },
      });
      setLastUpdated(new Date().toISOString());
      return (res.data ?? []).map(normalizeLog);
    },
    { errorToast: "无法加载操作记录", initialData: [] },
  );

  const columns = [
    {
      key: "createdAt" as keyof RequestLog,
      label: "时间",
      width: 140,
      render: (value: string) => (
        <span title={format(new Date(value), "PPpp", { locale: zhCN })}>
          {formatDistanceToNow(new Date(value), {
            addSuffix: true,
            locale: zhCN,
          })}
        </span>
      ),
    },
    {
      key: "operation" as keyof RequestLog,
      label: "操作",
      width: 130,
      render: (value: string) => (
        <Badge variant="outline" className={getOperationClassName(value)}>
          {value.toUpperCase()}
        </Badge>
      ),
    },
    {
      key: "detail" as keyof RequestLog,
      label: "对象",
      width: 360,
      render: (value: string) => (
        <span className="font-mono text-xs break-all text-onSurface-default-primary">
          {value || "--"}
        </span>
      ),
    },
    {
      key: "results" as keyof RequestLog,
      label: "结果数",
      width: 300,
      render: (value: number | null, row: RequestLog) => {
        const label = row.reason ? REASON_LABELS[row.reason] : undefined;
        return (
          <span className="flex items-center gap-2">
            {value === null ? (
              <span className="text-onSurface-default-tertiary">--</span>
            ) : (
              <span className="tabular-nums">{value}</span>
            )}
            {/* Any reason is worth showing: a 500 with a stashed input has no count at all,
                and an embedding failure can leave a partial count behind. */}
            {row.reason && (
              <span
                title={REASON_HINTS[row.reason] ?? row.reason}
                className="cursor-help whitespace-nowrap rounded border border-memBorder-primary bg-surface-default-secondary px-1.5 py-0.5 text-[11px] text-onSurface-default-secondary"
              >
                {label ?? row.reason}
              </span>
            )}
            {/* Beside the reason, not instead of it: "the model call failed" and "because the
                quota ran out" answer different questions. */}
            {row.errorKind && (
              <span
                title={KIND_HINTS[row.errorKind] ?? row.errorKind}
                data-testid={`kind-${row.id}`}
                className="cursor-help whitespace-nowrap rounded border border-amber-200 bg-amber-50 px-1.5 py-0.5 text-[11px] text-amber-700 dark:border-amber-900/40 dark:bg-amber-950/40 dark:text-amber-300"
              >
                {KIND_LABELS[row.errorKind] ?? row.errorKind}
              </span>
            )}
            {row.failedAddId !== null && (
              <Link
                href="/dashboard/memories?failed=1"
                data-testid={`stashed-${row.id}`}
                title="原文已暂存，可在「记忆」页重试"
                className="whitespace-nowrap rounded border border-amber-200 bg-amber-50 px-1.5 py-0.5 text-[11px] text-amber-700 hover:underline dark:border-amber-900/40 dark:bg-amber-950/40 dark:text-amber-300"
              >
                已暂存
              </Link>
            )}
          </span>
        );
      },
    },
    {
      key: "statusCode" as keyof RequestLog,
      label: "状态",
      width: 110,
      render: (value: number) => (
        <Badge variant="outline" className={getStatusClassName(value)}>
          {value}
        </Badge>
      ),
    },
    {
      key: "latencyMs" as keyof RequestLog,
      label: "耗时",
      width: 100,
      render: (value: number) => <span>{Math.round(value)} ms</span>,
    },
  ];

  return (
    <div className="space-y-6">
      <div className="flex items-start justify-between gap-4">
        <div className="space-y-1">
          <h1 className="text-xl font-semibold font-fustat">请求</h1>
          <p className="text-sm text-onSurface-default-secondary">
            对记忆执行过的每一次添加、搜索、更新和删除。
          </p>
          {lastUpdated && (
            <p className="text-xs text-onSurface-default-tertiary">
              最近更新{" "}
              {formatDistanceToNow(new Date(lastUpdated), {
                addSuffix: true,
                locale: zhCN,
              })}
            </p>
          )}
        </div>
        <Button
          variant="outline"
          onClick={() => {
            setPage(0);
            void refetch();
          }}
          disabled={isLoading}
        >
          <RefreshCw className="size-4 mr-2" />
          刷新
        </Button>
      </div>

      {error && (
        <Card className="border-memBorder-primary">
          <CardContent className="p-4 text-sm text-onSurface-danger-primary">
            {error}
          </CardContent>
        </Card>
      )}

      {isLoading ? (
        <TableSkeleton rows={6} columns={5} />
      ) : logs.length === 0 ? (
        <EmptyState
          title="还没有记忆操作"
          description="添加、搜索或删除一条记忆后，这里就会出现记录。"
          image="requests"
        />
      ) : (
        <>
          <Card className="border-memBorder-primary overflow-hidden">
            <DataTable
              data={logs.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE)}
              columns={columns}
              getRowKey={(row) => row.id}
              onRowClick={(row) =>
                setExpandedId((prev) => (prev === row.id ? null : row.id))
              }
              expandedRowKey={expandedId}
              expandedRow={(row) => <RequestDetail row={row} />}
            />
          </Card>
          {logs.length > PAGE_SIZE && (
            <div className="flex items-center justify-between text-sm text-onSurface-default-tertiary">
              <span>
                {page * PAGE_SIZE + 1}–
                {Math.min((page + 1) * PAGE_SIZE, logs.length)} / 共{" "}
                {logs.length} 条
              </span>
              <div className="flex gap-2">
                <Button
                  variant="outline"
                  size="sm"
                  disabled={page === 0}
                  onClick={() => setPage((p) => p - 1)}
                >
                  上一页
                </Button>
                <Button
                  variant="outline"
                  size="sm"
                  disabled={(page + 1) * PAGE_SIZE >= logs.length}
                  onClick={() => setPage((p) => p + 1)}
                >
                  下一页
                </Button>
              </div>
            </div>
          )}
        </>
      )}
    </div>
  );
}

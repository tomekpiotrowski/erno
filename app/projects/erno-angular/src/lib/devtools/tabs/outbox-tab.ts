import { ChangeDetectionStrategy, Component, input, output, signal } from '@angular/core';
import { OutboxEntry } from '../../sync/erno-database.service';
import { OutboxStatus } from '../../sync/erno-outbox.service';
import { ERNO_DEVTOOLS_STYLES } from '../erno-devtools.styles';
import { formatClock, outboxLabel, outboxTone, shortId, toneColor } from '../erno-devtools.util';

@Component({
  selector: 'erno-devtools-outbox-tab',
  imports: [],
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { style: 'display: contents' },
  styles: [ERNO_DEVTOOLS_STYLES],
  template: `
    <div class="srow">
      <span class="skey">status</span>
      <span class="sval">
        <span class="smain" [style.color]="toneColor(outboxTone(status(), rejected().length))">
          {{ outboxLabel(status()) }}
        </span>
        <span class="sdetail">
          {{ pending().length }} pending · {{ rejected().length }} refused
        </span>
      </span>
      <span class="smeta"></span>
    </div>

    @if (rejected().length === 0 && pending().length === 0) {
      <div class="empty">
        <span class="empty-title">Outbox empty</span>
        <span class="empty-sub">Queued changes waiting to reach the server appear here.</span>
      </div>
    }

    @for (entry of rejected(); track entry.id) {
      <div class="jkind">
        <div
          class="jrow"
          (click)="toggle(entry.id)"
          role="button"
          tabindex="0"
          (keydown.enter)="toggle(entry.id)"
        >
          <span class="caret" [class.open]="expandedId() === entry.id">▸</span>
          <span class="jname">
            <span>{{ entry.kind }}</span>
            <span class="xcount">#{{ entry.id }}</span>
          </span>
          <span class="jstat" [style.color]="toneColor('err')">
            {{ entry.lastStatus ? 'HTTP ' + entry.lastStatus : 'refused' }}
          </span>
          <span class="jtime">{{ formatClock(entry.createdAt) }}</span>
        </div>
        @if (expandedId() === entry.id) {
          <div class="jexp">
            <span class="sdetail" style="font-family: var(--dt-mono);">
              @if (entry.method && entry.path) {
                {{ entry.method }} {{ entry.path }}
              } @else {
                custom send
              }
              @for (rowId of entry.rowIds ?? []; track rowId) {
                · {{ shortId(rowId) }}
              }
            </span>
            <div class="errbox">
              <span class="err-msg">{{ entry.lastError ?? 'Server refused change' }}</span>
              @if (entry.responseBody != null) {
                <span class="sdetail" style="font-family: var(--dt-mono); white-space: pre-wrap; word-break: break-word;">
                  {{ formatBody(entry.responseBody) }}
                </span>
              }
              <span class="err-acts">
                <button
                  type="button"
                  class="ghost sm"
                  (click)="retryEntry.emit(entry.id); $event.stopPropagation()"
                >
                  retry
                </button>
                <button
                  type="button"
                  class="ghost sm mute"
                  (click)="discardEntry.emit(entry.id); $event.stopPropagation()"
                >
                  discard
                </button>
              </span>
            </div>
          </div>
        }
      </div>
    }

    @for (entry of pending(); track entry.id) {
      <div class="jkind">
        <div
          class="jrow"
          (click)="toggle(entry.id)"
          role="button"
          tabindex="0"
          (keydown.enter)="toggle(entry.id)"
        >
          <span class="caret" [class.open]="expandedId() === entry.id">▸</span>
          <span class="jname">
            <span>{{ entry.kind }}</span>
            <span class="xcount">#{{ entry.id }}</span>
          </span>
          <span class="jstat" [style.color]="toneColor('warn')">
            {{ entry.attempts > 0 ? 'try ' + entry.attempts : 'pending' }}
          </span>
          <span class="jtime">{{ formatClock(entry.createdAt) }}</span>
        </div>
        @if (expandedId() === entry.id) {
          <div class="jexp">
            <span class="sdetail" style="font-family: var(--dt-mono);">
              @if (entry.method && entry.path) {
                {{ entry.method }} {{ entry.path }}
              } @else {
                custom send
              }
              @for (rowId of entry.rowIds ?? []; track rowId) {
                · {{ shortId(rowId) }}
              }
            </span>
            @if (entry.lastError) {
              <span class="sdetail">{{ entry.lastError }}</span>
            }
            <div class="err-acts" style="padding-top: 6px;">
              <button
                type="button"
                class="ghost sm mute"
                (click)="discardEntry.emit(entry.id); $event.stopPropagation()"
              >
                discard
              </button>
            </div>
          </div>
        }
      </div>
    }
  `,
})
export class ErnoDevtoolsOutboxTab {
  readonly status = input<OutboxStatus>('idle');
  readonly pending = input<OutboxEntry[]>([]);
  readonly rejected = input<OutboxEntry[]>([]);
  readonly retryEntry = output<number>();
  readonly discardEntry = output<number>();

  readonly expandedId = signal<number | null>(null);

  readonly formatClock = formatClock;
  readonly outboxLabel = outboxLabel;
  readonly outboxTone = outboxTone;
  readonly shortId = shortId;
  readonly toneColor = toneColor;

  toggle(id: number): void {
    this.expandedId.update(current => (current === id ? null : id));
  }

  formatBody(body: unknown): string {
    if (typeof body === 'string') return body;
    try {
      return JSON.stringify(body, null, 2);
    } catch {
      return String(body);
    }
  }
}

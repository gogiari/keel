import React, { useState } from 'react';
import * as Tabs from '@radix-ui/react-tabs';
import * as Dialog from '@radix-ui/react-dialog';
import * as Popover from '@radix-ui/react-popover';
import * as Select from '@radix-ui/react-select';

const ENGINE_OPTIONS = [
  { id: 'v8', label: 'V8 152 (Fast API)', detail: 'Zero-JSON native DOM bindings' },
  { id: 'stylo', label: 'Mozilla Stylo 0.24', detail: 'Parallel CSS @layer & var() cascade' },
  { id: 'taffy', label: 'Taffy 0.16 + Parley', detail: 'In-place Flexbox/Grid & text shaping' },
];

export function App() {
  const [activeTab, setActiveTab] = useState('account');
  const [dialogOpen, setDialogOpen] = useState(false);
  const [popoverOpen, setPopoverOpen] = useState(false);
  const [selectedEngine, setSelectedEngine] = useState('v8');
  const [workspaceName, setWorkspaceName] = useState('Keel Desktop');
  const [savedBanner, setSavedBanner] = useState('Ready');

  const selectedLabel =
    ENGINE_OPTIONS.find((e) => e.id === selectedEngine)?.label ?? selectedEngine;

  const handleSaveDialog = () => {
    setSavedBanner(`Saved: ${workspaceName}`);
    setDialogOpen(false);
  };

  return (
    <div className="min-h-screen p-8 flex flex-col gap-6">
      {/* Header */}
      <div className="flex flex-row items-center justify-between">
        <div className="flex flex-col gap-1">
          <div className="text-2xl text-foreground">
            Keel × Radix UI / shadcn Primitives
          </div>
          <div className="text-sm text-muted">
            Unmodified @radix-ui/react-tabs · react-dialog · react-popover · react-select on Rust Arena DOM
          </div>
        </div>
        <div className="px-3 py-1 rounded-full bg-badge text-xs font-semibold">
          Unmodified Radix UI
        </div>
      </div>

      {/* Status bar */}
      <div className="grid grid-cols-3 gap-4">
        <div className="p-4 rounded-xl border bg-card flex flex-col gap-1">
          <div className="text-xs text-muted">Active Tab</div>
          <div id="active-tab-readout" className="text-base text-foreground">
            {activeTab}
          </div>
        </div>
        <div className="p-4 rounded-xl border bg-card flex flex-col gap-1">
          <div className="text-xs text-muted">Selected Engine</div>
          <div id="selected-engine-readout" className="text-base text-foreground">
            {selectedLabel}
          </div>
        </div>
        <div className="p-4 rounded-xl border bg-card flex flex-col gap-1">
          <div className="text-xs text-muted">Dialog / Workspace</div>
          <div id="dialog-status-readout" className="text-base text-emerald">
            {savedBanner}
          </div>
        </div>
      </div>

      {/* Interactive Controls Row: Dialog + Popover + Select */}
      <div className="p-5 rounded-2xl border bg-card flex flex-col gap-4">
        <div className="text-base text-foreground">
          Portals, Focus Scope, Dismissable Layer & Popper Positioning
        </div>
        <div className="flex flex-row items-center gap-4">
          {/* Unmodified Radix Dialog */}
          <Dialog.Root open={dialogOpen} onOpenChange={setDialogOpen}>
            <Dialog.Trigger asChild>
              <button id="dialog-trigger" className="btn-primary">
                Open Dialog
              </button>
            </Dialog.Trigger>
            <Dialog.Portal>
              <Dialog.Overlay id="dialog-overlay" className="dialog-overlay" />
              <Dialog.Content id="dialog-content" className="dialog-content">
                <div className="flex flex-col gap-1">
                  <Dialog.Title id="dialog-title" className="text-lg text-foreground">
                    Workspace Settings
                  </Dialog.Title>
                  <Dialog.Description className="text-sm text-muted">
                    Rendered via React createPortal into document.body with Radix FocusScope and Escape dismissal.
                  </Dialog.Description>
                </div>

                <div className="flex flex-col gap-2">
                  <label className="text-xs text-muted" htmlFor="dialog-name-input">
                    Workspace Name
                  </label>
                  <input
                    id="dialog-name-input"
                    className="shadcn-input"
                    value={workspaceName}
                    onChange={(e) => setWorkspaceName(e.target.value)}
                  />
                </div>

                <div className="flex flex-row items-center justify-end gap-2">
                  <Dialog.Close asChild>
                    <button id="dialog-close" className="btn-outline">
                      Cancel
                    </button>
                  </Dialog.Close>
                  <button id="dialog-save" className="btn-primary" onClick={handleSaveDialog}>
                    Save Changes
                  </button>
                </div>
              </Dialog.Content>
            </Dialog.Portal>
          </Dialog.Root>

          {/* Unmodified Radix Popover */}
          <Popover.Root open={popoverOpen} onOpenChange={setPopoverOpen}>
            <Popover.Trigger asChild>
              <button id="popover-trigger" className="btn-outline">
                Toggle Popover
              </button>
            </Popover.Trigger>
            <Popover.Portal>
              <Popover.Content
                id="popover-content"
                className="popover-content"
                sideOffset={8}
                align="start"
              >
                <div className="text-base text-foreground">Engine Diagnostics</div>
                <div className="text-xs text-muted">
                  Positioned via @floating-ui/dom using real Stylo getComputedStyle and Taffy getBoundingClientRect.
                </div>
                <div className="flex flex-row items-center justify-between p-3 rounded-lg bg-muted border">
                  <div className="text-xs text-muted">Observers</div>
                  <div className="text-xs text-emerald font-semibold">
                    Resize · Mutation · Intersection
                  </div>
                </div>
                <div className="flex flex-row justify-end">
                  <Popover.Close asChild>
                    <button id="popover-close" className="btn-outline">
                      Close
                    </button>
                  </Popover.Close>
                </div>
              </Popover.Content>
            </Popover.Portal>
          </Popover.Root>

          {/* Unmodified Radix Select */}
          <Select.Root value={selectedEngine} onValueChange={setSelectedEngine}>
            <Select.Trigger id="select-trigger" className="select-trigger" aria-label="Engine">
              <Select.Value id="select-value" placeholder="Select subsystem..." />
              <Select.Icon className="text-muted text-xs">v</Select.Icon>
            </Select.Trigger>
            <Select.Portal>
              <Select.Content
                id="select-content"
                className="select-content"
                position="popper"
                sideOffset={6}
              >
                <Select.Viewport className="select-viewport">
                  {ENGINE_OPTIONS.map((opt) => (
                    <Select.Item
                      key={opt.id}
                      id={`select-opt-${opt.id}`}
                      value={opt.id}
                      className="select-item"
                    >
                      <Select.ItemText>{opt.label}</Select.ItemText>
                    </Select.Item>
                  ))}
                </Select.Viewport>
              </Select.Content>
            </Select.Portal>
          </Select.Root>
        </div>
      </div>

      {/* Unmodified Radix Tabs */}
      <Tabs.Root
        value={activeTab}
        onValueChange={setActiveTab}
        className="flex flex-col gap-3"
      >
        <Tabs.List className="tabs-list" aria-label="Architecture Sections">
          <Tabs.Trigger id="tab-account" value="account" className="tabs-trigger">
            Account
          </Tabs.Trigger>
          <Tabs.Trigger id="tab-security" value="security" className="tabs-trigger">
            Security
          </Tabs.Trigger>
          <Tabs.Trigger id="tab-billing" value="billing" className="tabs-trigger">
            Billing
          </Tabs.Trigger>
        </Tabs.List>

        <Tabs.Content id="panel-account" value="account" className="tabs-content flex flex-col gap-2">
          <div className="text-base text-foreground">Account Profile</div>
          <div className="text-sm text-muted">
            Manage workspace identity ({workspaceName}) and default runtime subsystem ({selectedLabel}).
          </div>
        </Tabs.Content>

        <Tabs.Content id="panel-security" value="security" className="tabs-content flex flex-col gap-2">
          <div className="text-base text-foreground">Security & Sandboxing</div>
          <div className="text-sm text-muted">
            Zero-WebView architecture: direct V8 isolate over Rust Arena DOM with Stylo CSS cascade.
          </div>
        </Tabs.Content>

        <Tabs.Content id="panel-billing" value="billing" className="tabs-content flex flex-col gap-2">
          <div className="text-base text-foreground">Billing & Quotas</div>
          <div className="text-sm text-muted">
            Local native desktop runtime with zero external browser process overhead.
          </div>
        </Tabs.Content>
      </Tabs.Root>
    </div>
  );
}

use crate::config::Config;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedUnit {
    pub relative_path: String,
    pub content: String,
}

pub fn render_systemd_units(cfg: &Config, binary_path: &str) -> Vec<RenderedUnit> {
    let prio_group = cfg.groups.primary_priority_group();
    let batch_slice = format!(
        "[Unit]\nDescription=JobShift background batch jobs: capped memory, idle CPU weight\n\n[Slice]\nCPUWeight=idle\nMemoryHigh={}\nMemoryMax={}\nMemorySwapMax={}\n",
        cfg.memory_high.idle, cfg.slices.batch_memory_max, cfg.slices.batch_memory_swap_max
    );

    let prio_slice = format!(
        "[Unit]\nDescription=JobShift priority jobs: normal CPU weight, protected memory ceiling\n\n[Slice]\nCPUWeight={}\nMemoryHigh={}\n",
        cfg.prio_cpu_weight.normal, cfg.slices.priority_memory_high
    );

    let pueued_dropin = format!(
        "# Keep pueued outside {} so task memory ceilings cannot throttle the queue daemon.\n[Service]\nMemoryMin=64M\nExecStartPost=-/bin/sh -c 'sleep 1; pueue group add {} -p {}; pueue group add {} -p {}; pueue group add {} -p {}; pueue parallel {} -g {}; pueue parallel {} -g {}; pueue parallel {} -g {}; pueue parallel {} -g {}'\nExecStart=\nExecStart=/usr/bin/pueued\n",
        cfg.slices.batch,
        cfg.groups.gpu,
        cfg.groups.gpu_slots,
        cfg.groups.background,
        cfg.slots.idle,
        prio_group,
        cfg.groups.priority_slots,
        cfg.groups.gpu_slots,
        cfg.groups.gpu,
        cfg.groups.priority_slots,
        prio_group,
        cfg.slots.idle,
        cfg.groups.background,
        cfg.groups.default_slots,
        cfg.groups.default,
    );

    let daemon_service = format!(
        "[Unit]\nDescription=JobShift desktop-aware job governor, game preemption, and boot recovery\nAfter=pueued.service graphical-session.target\n\n[Service]\nExecStartPre=-{binary_path} recover\nExecStart={binary_path} daemon\nExecStopPost={binary_path} release\nRestart=always\nRestartSec=5\nEnvironment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin\n\n[Install]\nWantedBy=default.target\n"
    );

    vec![
        RenderedUnit {
            relative_path: format!("systemd/user/{}", cfg.slices.batch),
            content: batch_slice,
        },
        RenderedUnit {
            relative_path: format!("systemd/user/{}", cfg.slices.priority),
            content: prio_slice,
        },
        RenderedUnit {
            relative_path: "systemd/user/pueued.service.d/jobshift.conf".to_string(),
            content: pueued_dropin,
        },
        RenderedUnit {
            relative_path: "systemd/user/jobshiftd.service".to_string(),
            content: daemon_service,
        },
    ]
}

pub fn render_pueue_shell_snippet(binary_path: &str) -> String {
    format!(
        "daemon:\n  shell_command:\n    - {binary_path}\n    - exec\n    - --dispatch\n    - \"{{{{ pueue_command_string }}}}\"\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_expected_systemd_units() {
        let units = render_systemd_units(&Config::default(), "/usr/local/bin/jobshift");
        assert_eq!(units.len(), 4);
        assert!(units[0].content.contains("CPUWeight=idle"));
        assert!(units[1].content.contains("MemoryHigh=16G"));
        assert!(units[2].content.contains("MemoryMin=64M"));
        assert!(
            units[3]
                .content
                .contains("ExecStart=/usr/local/bin/jobshift daemon")
        );
    }
}

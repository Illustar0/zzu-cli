//! 本科教务系统查询子命令（`zzu eas`）。
//!
//! 实现学期校历、课表切片与 `iCalendar` 导出、成绩单筛选、待考安排、培养方案进度、
//! 教室参照目录与教室占用（含并发分页、本地空闲筛选与严格 `--input-json` 校验）。

use std::{
    collections::{HashMap, HashSet},
    fs,
};

use jiff::{
    ToSpan, ZonedDateTime,
    civil::{Date, Time, Weekday},
};
use zzu::eas::{
    CalendarExportOptions, ClassSession, ClassroomCatalog, ClassroomFetchOptions,
    ClassroomOccupancy, ClassroomPage, ClassroomQuery, CompletionStatus, CourseGrade, CourseUnit,
    DEFAULT_CLASSROOM_CONCURRENCY, DEFAULT_CLASSROOM_PAGE_SIZE, DayPart, Exam, GradeState,
    PlanCourse, PlanModule, ProgramCompletion, Semester, SemesterSeason, Timetable,
    TimetableOptions, Transcript,
};

use crate::{
    cli::{
        ClassroomsQueryInput, CurrentSemesterOutput, EasClassroomsArgs, EasCommand, EasGradesArgs,
        EasPlanArgs, EasSubcommand, EasTimetableArgs, OutputFormat, TimeRangeSpec, UnitRangeSpec,
        WeekSelector,
    },
    error::{CliError, CliResult, ErrorCode},
    output::HumanView,
    session::{AppContext, ClassroomPageRequest, EasPort},
};

const CREDIT_EPSILON: f64 = 1e-6;
const MAX_CANDIDATE_PREVIEW: usize = 12;

/// 执行 `zzu eas` 领域子命令。
///
/// # Errors
///
/// 未认证、输入参数无效、目标学期不存在或教务接口异常时，
/// 返回对应确定性退出码的 [`CliError`]。
pub(crate) async fn run(cmd: &EasCommand, ctx: &mut AppContext<'_>) -> CliResult<()> {
    match &cmd.subcommand {
        EasSubcommand::CurrentSemester => run_current_semester(ctx).await,
        EasSubcommand::Semesters => run_semesters(ctx).await,
        EasSubcommand::Timetable(args) => run_timetable(args, ctx).await,
        EasSubcommand::Grades(args) => run_grades(args, ctx).await,
        EasSubcommand::Exams => run_exams(ctx).await,
        EasSubcommand::Plan(args) => run_plan(args, ctx).await,
        EasSubcommand::ClassroomCatalog => run_classroom_catalog(ctx).await,
        EasSubcommand::Classrooms(args) => run_classrooms(args, ctx).await,
    }
}

// ---------------------------------------------------------------------------
// current-semester 与离线教学周换算
// ---------------------------------------------------------------------------

async fn run_current_semester(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let eas = ctx.eas_session().await?;
    let semester = eas.current_semester()?;
    let output = build_current_semester_output(semester, ctx.today_shanghai());
    ctx.output.render(&output, build_current_semester_table)
}

/// 按 `ABI.md` 离线教学周规则构造当前学期与今日教学周输出。
///
/// 依据 [`Semester::week_start_on_sunday`] 将 `start_date` 与 `today` 回退至各自周首日，
/// 按周偏移量索引 [`Semester::week_indices`]；不在学期起止日期内或超出周表范围时返回 `None`。
#[must_use]
pub(crate) fn build_current_semester_output(
    semester: Semester,
    today: Date,
) -> CurrentSemesterOutput {
    let current_week = compute_teaching_week(&semester, today);
    CurrentSemesterOutput {
        semester,
        today,
        current_week,
    }
}

/// 纯函数：按学期校历规则离线计算指定公历日期所属的教学周序号。
#[must_use]
pub(crate) fn compute_teaching_week(semester: &Semester, date: Date) -> Option<u32> {
    semester.week_of(date)
}

fn build_current_semester_table(output: &CurrentSemesterOutput) -> HumanView {
    let semester = &output.semester;
    let week_start_label = if semester.week_start_on_sunday {
        "周日"
    } else {
        "周一"
    };
    let current_week_text = output.current_week.map_or_else(
        || "不在学期范围内".to_owned(),
        |week| format!("第 {week} 周"),
    );

    HumanView::detail()
        .with_row(["学期 ID", &semester.id.to_string()])
        .with_row(["学期代码", &semester.code])
        .with_row(["学期名称", &semester.name_zh])
        .with_row([
            "学年季节",
            &format!(
                "{} / {}",
                semester.school_year,
                format_season(&semester.season)
            ),
        ])
        .with_row([
            "起止日期",
            &format!("{} ~ {}", semester.start_date, semester.end_date),
        ])
        .with_row([
            "教学周数",
            &format!(
                "{} 周（周首日：{week_start_label}）",
                semester.week_indices.len()
            ),
        ])
        .with_row(["今日日期", &output.today.to_string()])
        .with_row(["当前教学周", &current_week_text])
}

// ---------------------------------------------------------------------------
// semesters
// ---------------------------------------------------------------------------

async fn run_semesters(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let eas = ctx.eas_session().await?;
    let semesters = eas.semesters().await?;
    ctx.output
        .render(&semesters, |items| build_semesters_table(items))
}

fn build_semesters_table(semesters: &[Semester]) -> HumanView {
    let is_code_identical_to_name = !semesters.is_empty()
        && semesters
            .iter()
            .all(|semester| semester.code == semester.name_zh);

    if is_code_identical_to_name {
        let mut table = HumanView::new(["ID", "学期", "学年", "季节", "起止日期", "周数"])
            .align_right([5])
            .with_preferred_columns([0, 1, 2, 3, 5])
            .with_empty_message("未查询到可见学期记录");
        for semester in semesters {
            table.push_row([
                semester.id.to_string(),
                semester.code.clone(),
                semester.school_year.clone(),
                format_season(&semester.season).to_owned(),
                format!("{} ~ {}", semester.start_date, semester.end_date),
                semester.week_indices.len().to_string(),
            ]);
        }
        return table;
    }

    let mut table = HumanView::new(["ID", "代码", "学期名称", "学年", "季节", "起止日期", "周数"])
        .align_right([6])
        .with_preferred_columns([0, 3, 4, 6])
        .with_empty_message("未查询到可见学期记录");
    for semester in semesters {
        table.push_row([
            semester.id.to_string(),
            semester.code.clone(),
            semester.name_zh.clone(),
            semester.school_year.clone(),
            format_season(&semester.season).to_owned(),
            format!("{} ~ {}", semester.start_date, semester.end_date),
            semester.week_indices.len().to_string(),
        ]);
    }
    table
}

// ---------------------------------------------------------------------------
// timetable（语义切片与 iCalendar 导出）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TimetableSlice {
    Full,
    Date(Date),
    Week(WeekSelector),
}

async fn run_timetable(args: &EasTimetableArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let today = ctx.today_shanghai();
    let slice = resolve_timetable_slice(args, today)?;

    let eas = ctx.eas_session().await?;
    let options = TimetableOptions {
        include_experiments: !args.is_no_experiments,
    };
    let timetable = eas.timetable(args.semester_id, options).await?;
    let sliced = slice_timetable(timetable, slice, today);
    ctx.output.redirect(args.output_file.as_deref())?;

    if ctx.output.effective_format() == OutputFormat::Ics {
        let export_options = CalendarExportOptions {
            alarm_minutes_before: args.alarm_minutes.clone(),
            calendar_name: args.calendar_name.clone(),
            ..CalendarExportOptions::default()
        };
        let calendar = sliced.to_calendar(&export_options)?;
        return ctx.output.write_raw(&calendar.to_string());
    }

    ctx.output
        .render(&sliced, |item| build_timetable_table(item, slice, today))
}

fn resolve_timetable_slice(args: &EasTimetableArgs, today: Date) -> CliResult<TimetableSlice> {
    let active_count = usize::from(args.is_today)
        + usize::from(args.is_tomorrow)
        + usize::from(args.date.is_some())
        + usize::from(args.week.is_some())
        + usize::from(args.is_full);
    if active_count > 1 {
        return Err(CliError::invalid_input(
            "课表切片参数互斥，不能同时指定多个范围标志",
            "请仅选择 --today、--tomorrow、--date、--week 或 --full 之一。",
        ));
    }

    if args.is_today {
        return Ok(TimetableSlice::Date(today));
    }
    if args.is_tomorrow {
        let tomorrow = today.checked_add(1.days()).map_err(|error| {
            CliError::invalid_input(
                format!("无法计算明日日期：{error}"),
                "请改用 --date 显式指定有效公历日期。",
            )
        })?;
        return Ok(TimetableSlice::Date(tomorrow));
    }
    if let Some(date) = args.date {
        return Ok(TimetableSlice::Date(date));
    }
    if let Some(week) = args.week {
        return Ok(TimetableSlice::Week(week));
    }
    Ok(TimetableSlice::Full)
}

fn slice_timetable(timetable: Timetable, slice: TimetableSlice, today: Date) -> Timetable {
    let filtered_sessions: Vec<ClassSession> = match slice {
        TimetableSlice::Full => return timetable,
        TimetableSlice::Date(target_date) => timetable
            .sessions
            .into_iter()
            .filter(|session| session.date == target_date)
            .collect(),
        TimetableSlice::Week(WeekSelector::Number(week_number)) => {
            let target_week = week_number.get();
            timetable
                .sessions
                .into_iter()
                .filter(|session| session.week_index == target_week)
                .collect()
        }
        TimetableSlice::Week(WeekSelector::Current) => {
            let Some(current_week) = compute_teaching_week(&timetable.semester, today) else {
                return Timetable {
                    semester: timetable.semester,
                    units: timetable.units,
                    classes: Vec::new(),
                    sessions: Vec::new(),
                };
            };
            timetable
                .sessions
                .into_iter()
                .filter(|session| session.week_index == current_week)
                .collect()
        }
    };

    let referenced_class_ids: HashSet<i64> = filtered_sessions
        .iter()
        .map(|session| session.class_id)
        .collect();
    let filtered_classes = timetable
        .classes
        .into_iter()
        .filter(|class| referenced_class_ids.contains(&class.id))
        .collect();

    Timetable {
        semester: timetable.semester,
        units: timetable.units,
        classes: filtered_classes,
        sessions: filtered_sessions,
    }
}

fn build_timetable_table(timetable: &Timetable, slice: TimetableSlice, today: Date) -> HumanView {
    match slice {
        TimetableSlice::Date(date) => build_day_timetable_table(timetable, date),
        TimetableSlice::Week(selector) => {
            let week = match selector {
                WeekSelector::Number(number) => Some(number.get()),
                WeekSelector::Current => compute_teaching_week(&timetable.semester, today),
            };
            build_week_timetable_table(timetable, week)
        }
        TimetableSlice::Full => build_full_timetable_table(timetable),
    }
}

fn build_day_timetable_table(timetable: &Timetable, date: Date) -> HumanView {
    let weekday = format_civil_weekday(date.weekday());
    let title = match compute_teaching_week(&timetable.semester, date) {
        Some(week) => format!(
            "{date} {weekday}（{} 第 {week} 周）",
            timetable.semester.code
        ),
        None => format!("{date} {weekday}（{}）", timetable.semester.code),
    };
    let mut table = HumanView::new(["节次", "时间", "课程", "类型", "教师", "地点"])
        .with_title(title)
        .with_preferred_columns([0, 1, 3, 4])
        .with_empty_message("当前范围内没有排课记录");

    for session in &timetable.sessions {
        table.push_row([
            format_session_units(session),
            format_zoned_range(&session.start_time, &session.end_time),
            format_session_title(timetable, session),
            session.kind.label_zh().to_owned(),
            format_session_teachers(session),
            format_session_place(session),
        ]);
    }
    table
}

fn build_week_timetable_table(timetable: &Timetable, week: Option<u32>) -> HumanView {
    let title = week.map_or_else(
        || timetable.semester.code.clone(),
        |week_num| format!("{} 第 {week_num} 周", timetable.semester.code),
    );
    let mut table = HumanView::new(["日期", "节次", "时间", "课程", "类型", "教师", "地点"])
        .with_title(title)
        .with_preferred_columns([0, 1, 2, 4, 5])
        .with_empty_message("当前范围内没有排课记录");

    for session in &timetable.sessions {
        let short_date = format!(
            "{:02}-{:02} {}",
            session.date.month(),
            session.date.day(),
            format_weekday(session.weekday)
        );
        table.push_row([
            short_date,
            format_session_units(session),
            format_zoned_range(&session.start_time, &session.end_time),
            format_session_title(timetable, session),
            session.kind.label_zh().to_owned(),
            format_session_teachers(session),
            format_session_place(session),
        ]);
    }
    table
}

fn build_full_timetable_table(timetable: &Timetable) -> HumanView {
    let mut table = HumanView::new([
        "日期", "星期", "周次", "节次", "时间", "课程", "类型", "教师", "地点",
    ])
    .with_title(format!("{} 整学期课表", timetable.semester.code))
    .align_right([2])
    .with_preferred_columns([0, 1, 2, 3, 4, 6])
    .with_empty_message("当前范围内没有排课记录");

    for session in &timetable.sessions {
        table.push_row([
            session.date.to_string(),
            format_weekday(session.weekday).to_owned(),
            format!("第 {} 周", session.week_index),
            format_session_units(session),
            format_zoned_range(&session.start_time, &session.end_time),
            format_session_title(timetable, session),
            session.kind.label_zh().to_owned(),
            format_session_teachers(session),
            format_session_place(session),
        ]);
    }
    table
}

fn format_session_teachers(session: &ClassSession) -> String {
    if session.teachers.is_empty() {
        return "待定".to_owned();
    }
    session
        .teachers
        .iter()
        .map(|teacher| teacher.name_zh.as_str())
        .collect::<Vec<_>>()
        .join("、")
}

fn format_session_place(session: &ClassSession) -> String {
    if let Some(room) = &session.room {
        let campus = room.campus.name_zh.trim();
        let building = room.building.name_zh.trim();
        let room_name = room.name_zh.trim();
        let mut parts = Vec::with_capacity(3);
        if !campus.is_empty() {
            parts.push(campus);
        }
        if !building.is_empty() && !room_name.starts_with(building) {
            parts.push(building);
        }
        if !room_name.is_empty() {
            parts.push(room_name);
        }
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    session
        .custom_place
        .as_deref()
        .map(str::trim)
        .filter(|place| !place.is_empty())
        .unwrap_or("待定")
        .to_owned()
}

fn format_session_title(timetable: &Timetable, session: &ClassSession) -> String {
    let Some(class) = timetable.class(session.class_id) else {
        return format!("教学班 #{}", session.class_id);
    };
    match &session.experiment_project {
        Some(project) if project.name_zh != class.course.name_zh => {
            format!("{} - {}", class.course.name_zh, project.name_zh)
        }
        _ => class.course.name_zh.clone(),
    }
}

fn format_session_units(session: &ClassSession) -> String {
    match (
        session.start_unit_name_zh.as_deref(),
        session.end_unit_name_zh.as_deref(),
    ) {
        (Some(start_name), Some(end_name))
            if start_name != session.start_unit.to_string()
                || end_name != session.end_unit.to_string() =>
        {
            if start_name == end_name {
                start_name.to_owned()
            } else {
                format!("{start_name}-{end_name}")
            }
        }
        _ if session.start_unit == session.end_unit => format!("第 {} 节", session.start_unit),
        _ => format!("第 {}-{} 节", session.start_unit, session.end_unit),
    }
}

// ---------------------------------------------------------------------------
// grades
// ---------------------------------------------------------------------------

async fn run_grades(args: &EasGradesArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let eas = ctx.eas_session().await?;
    let transcript = eas.transcript().await?;
    let summary = format_transcript_summary(&transcript);
    let filtered = filter_transcript_by_semester(transcript, args.semester_id);
    ctx.output
        .render(&filtered, |data| build_grades_table(data, &summary))
}

fn filter_transcript_by_semester(
    mut transcript: Transcript,
    semester_id: Option<i64>,
) -> Transcript {
    if let Some(target_semester_id) = semester_id {
        transcript
            .grades
            .retain(|grade| grade.semester.id == target_semester_id);
    }
    transcript
}

fn build_grades_table(transcript: &Transcript, summary: &str) -> HumanView {
    let empty_message = format!("当前范围内没有成绩记录（{summary}）");
    let mut table = HumanView::new([
        "学期",
        "课程代码",
        "课程名称",
        "学分",
        "成绩",
        "绩点",
        "状态",
    ])
    .with_empty_message(empty_message);

    for grade in &transcript.grades {
        table.push_row([
            grade.semester.name_zh.clone(),
            grade.course_code.clone(),
            grade.course_name_zh.clone(),
            grade.credits.map_or_else(|| "-".to_owned(), format_number),
            format_grade_score(grade),
            grade.grade_point.map_or_else(|| "-".to_owned(), format_gpa),
            format_grade_status(grade),
        ]);
    }

    table.align_right([3, 4, 5]).with_footer(summary)
}

fn format_transcript_summary(transcript: &Transcript) -> String {
    let mut parts = vec![format!(
        "累计已修 {} 门，合计 {} 学分",
        transcript.grades.len(),
        format_number(transcript.earned_credits())
    )];
    if let Some(gpa) = transcript.gpa {
        parts.push(format!("累计 GPA：{}", format_gpa(gpa)));
    }
    if let Some(rank) = transcript.rank {
        parts.push(format!("专业排名：{}/{}", rank.rank, rank.total));
    }
    parts.join("，")
}

fn format_grade_score(grade: &CourseGrade) -> String {
    if grade.state == GradeState::EvaluationRequired {
        return "待评教".to_owned();
    }
    grade.final_score.clone().unwrap_or_else(|| "-".to_owned())
}

fn format_grade_status(grade: &CourseGrade) -> String {
    let base = match &grade.state {
        GradeState::EvaluationRequired => "待评教".to_owned(),
        GradeState::DeferredPending => "待缓考".to_owned(),
        GradeState::Normal => match grade.is_passed {
            Some(true) => "通过".to_owned(),
            Some(false) => "未通过".to_owned(),
            None => "待定".to_owned(),
        },
        GradeState::Other(other) => other.clone(),
    };
    if grade.is_retake {
        format!("{base}（重修）")
    } else {
        base
    }
}

// ---------------------------------------------------------------------------
// exams
// ---------------------------------------------------------------------------

async fn run_exams(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let eas = ctx.eas_session().await?;
    let exams = eas.exams().await?;
    ctx.output.render(&exams, |items| build_exams_table(items))
}

fn build_exams_table(exams: &[Exam]) -> HumanView {
    let mut table = HumanView::new([
        "日期",
        "星期",
        "时间",
        "课程名称",
        "考试类型",
        "考场地点",
        "座位号",
    ])
    .with_empty_message("当前没有待考安排");

    for exam in exams {
        let date_text = exam
            .date
            .map_or_else(|| "待定".to_owned(), |date| date.to_string());
        let weekday_text = exam
            .weekday
            .map_or_else(|| "待定".to_owned(), |day| format_weekday(day).to_owned());
        let time_text = match (&exam.start_time, &exam.end_time) {
            (Some(start), Some(end)) => format_zoned_range(start, end),
            _ => "待定".to_owned(),
        };
        let exam_type = exam
            .exam_type
            .as_ref()
            .map_or("-", |entity| entity.name_zh.as_str());
        let place = exam.place.as_deref().unwrap_or("待定");
        let seat = exam.seat_number.as_deref().unwrap_or("-");

        table.push_row([
            date_text,
            weekday_text,
            time_text,
            exam.course_name_zh.clone(),
            exam_type.to_owned(),
            place.to_owned(),
            seat.to_owned(),
        ]);
    }
    table
}

// ---------------------------------------------------------------------------
// plan
// ---------------------------------------------------------------------------

async fn run_plan(args: &EasPlanArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let eas = ctx.eas_session().await?;
    let completions = eas.program_completion().await?;
    let is_courses_shown = args.is_courses_shown;
    ctx.output.render(&completions, |items| {
        build_plan_table(items, is_courses_shown)
    })
}

struct PlanRowContext<'a> {
    cultivate_name: &'a str,
    depth: usize,
}

fn build_plan_table(completions: &[ProgramCompletion], is_courses_shown: bool) -> HumanView {
    if is_courses_shown {
        build_plan_courses_table(completions)
    } else {
        build_plan_summary_table(completions)
    }
}

fn build_plan_summary_table(completions: &[ProgramCompletion]) -> HumanView {
    let mut table = HumanView::new([
        "培养类别",
        "模块层级",
        "要求学分",
        "已通过",
        "在修",
        "免修",
        "状态",
    ])
    .align_right([2, 3, 4, 5])
    .with_preferred_columns([0, 2, 3, 4, 5])
    .with_empty_message("未查询到培养方案完成进度");

    for completion in completions {
        let passed_total = completion.passed_credits();
        let taking_total = completion.taking_credits();
        let exempt_total: f64 = completion
            .modules
            .iter()
            .map(|module| module.exempt_credits)
            .sum();
        let out_count = completion.out_of_plan_courses.len();
        let summary_status =
            if passed_total + exempt_total + CREDIT_EPSILON >= completion.required_credits {
                format!("已达标（计划外 {out_count} 门）")
            } else {
                format!(
                    "在修 {} 学分（计划外 {out_count} 门）",
                    format_number(taking_total)
                )
            };

        table.push_row([
            completion.cultivate_type.name_zh.clone(),
            "【方案总计】".to_owned(),
            format_number(completion.required_credits),
            format_number(passed_total),
            format_number(taking_total),
            format_number(exempt_total),
            summary_status,
        ]);

        let row_ctx = PlanRowContext {
            cultivate_name: &completion.cultivate_type.name_zh,
            depth: 0,
        };
        for module in &completion.modules {
            append_plan_module_rows(&mut table, module, &row_ctx);
        }
    }
    table
}

fn append_plan_module_rows(
    table: &mut HumanView,
    module: &PlanModule,
    row_ctx: &PlanRowContext<'_>,
) {
    let label = if row_ctx.depth == 0 {
        module.kind.name_zh.clone()
    } else {
        let indent = "  ".repeat(row_ctx.depth.saturating_sub(1));
        format!("{indent}└─ {}", module.kind.name_zh)
    };

    table.push_row([
        row_ctx.cultivate_name.to_owned(),
        label,
        format_number(module.required_credits),
        format_number(module.passed_credits),
        format_number(module.taking_credits),
        format_number(module.exempt_credits),
        format_plan_module_status(module),
    ]);

    let child_ctx = PlanRowContext {
        cultivate_name: row_ctx.cultivate_name,
        depth: row_ctx.depth + 1,
    };
    for child in &module.children {
        append_plan_module_rows(table, child, &child_ctx);
    }
}

fn format_plan_module_status(module: &PlanModule) -> String {
    let completed = module.passed_credits + module.exempt_credits;
    if module.status == CompletionStatus::Passed
        || completed + CREDIT_EPSILON >= module.required_credits
    {
        return "已修满".to_owned();
    }
    if completed + module.taking_credits + CREDIT_EPSILON >= module.required_credits {
        return "在修可达标".to_owned();
    }
    let deficit = (module.required_credits - completed).max(0.0);
    format!("未修满（差 {} 学分）", format_number(deficit))
}

fn build_plan_courses_table(completions: &[ProgramCompletion]) -> HumanView {
    let mut table = HumanView::new([
        "模块",
        "课程代码",
        "课程名称",
        "性质",
        "学分",
        "成绩",
        "状态",
    ])
    .align_right([4, 5])
    .with_preferred_columns([1, 3, 4, 5, 6])
    .with_empty_message("未查询到培养方案课程明细");

    let has_multiple_cultivates = completions.len() > 1;
    for completion in completions {
        let root_prefix = if has_multiple_cultivates {
            completion.cultivate_type.name_zh.as_str()
        } else {
            ""
        };
        for module in &completion.modules {
            append_plan_course_rows(&mut table, module, root_prefix);
        }
        if !completion.out_of_plan_courses.is_empty() {
            let out_label = if root_prefix.is_empty() {
                "计划外课程".to_owned()
            } else {
                format!("{root_prefix} / 计划外课程")
            };
            for course in &completion.out_of_plan_courses {
                push_plan_course_row(&mut table, &out_label, course);
            }
        }
    }

    if !table.rows.is_empty() {
        let total = table.rows.len();
        table = table.with_footer(format!("共 {total} 门课程"));
    }
    table
}

fn append_plan_course_rows(table: &mut HumanView, module: &PlanModule, prefix: &str) {
    let module_label = if prefix.is_empty() {
        module.kind.name_zh.clone()
    } else {
        format!("{prefix} / {}", module.kind.name_zh)
    };
    for course in &module.courses {
        push_plan_course_row(table, &module_label, course);
    }
    for child in &module.children {
        append_plan_course_rows(table, child, &module_label);
    }
}

fn push_plan_course_row(table: &mut HumanView, module_label: &str, course: &PlanCourse) {
    let nature = course.course_type.as_ref().map_or_else(
        || {
            if course.is_compulsory {
                "必修"
            } else {
                "选修"
            }
        },
        |entity| entity.name_zh.as_str(),
    );
    let credits = course.credits.map_or_else(|| "-".to_owned(), format_number);
    let score = course
        .score
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("-");
    table.push_row([
        module_label.to_owned(),
        course.course_code.clone(),
        course.course_name_zh.clone(),
        nature.to_owned(),
        credits,
        score.to_owned(),
        format_completion_status(&course.status).to_owned(),
    ]);
}

// ---------------------------------------------------------------------------
// classroom-catalog
// ---------------------------------------------------------------------------

async fn run_classroom_catalog(ctx: &mut AppContext<'_>) -> CliResult<()> {
    let eas = ctx.eas_session().await?;
    let catalog = eas.classroom_catalog().await?;
    ctx.output.render(&catalog, build_classroom_catalog_table)
}

fn build_classroom_catalog_table(catalog: &ClassroomCatalog) -> HumanView {
    let mut table = HumanView::new(["分类", "ID / 序号", "名称", "补充信息"])
        .with_preferred_columns([0, 1])
        .with_empty_message("未查询到教室参照目录");

    let campus_names: HashMap<i64, &str> = catalog
        .campuses
        .iter()
        .map(|campus| (campus.id, campus.name_zh.as_str()))
        .collect();

    for campus in &catalog.campuses {
        let status = if campus.enabled { "启用" } else { "停用" };
        table.push_row([
            "校区".to_owned(),
            campus.id.to_string(),
            campus.name_zh.clone(),
            format!("代码：{}，状态：{status}", campus.code),
        ]);
    }

    for building in &catalog.buildings {
        let campus_label = campus_names
            .get(&building.campus_id)
            .copied()
            .unwrap_or("未知校区");
        table.push_row([
            "教学楼".to_owned(),
            building.id.to_string(),
            building.name_zh.clone(),
            format!("所属校区：{campus_label}（ID {}）", building.campus_id),
        ]);
    }

    for room_type in &catalog.room_types {
        table.push_row([
            "教室类型".to_owned(),
            room_type.id.to_string(),
            room_type.name_zh.clone(),
            format!("代码：{}", room_type.code),
        ]);
    }

    if !catalog.floors.is_empty() {
        table.push_row([
            "楼层".to_owned(),
            "-".to_owned(),
            format_floor_ranges(&catalog.floors),
            format!("共 {} 层", catalog.floors.len()),
        ]);
    }

    for unit in &catalog.units {
        let index_text = unit.index.to_string();
        let unit_label = if unit.name_zh.trim() == index_text {
            format!("第 {} 节", unit.index)
        } else {
            unit.name_zh.clone()
        };
        table.push_row([
            "作息节次".to_owned(),
            index_text,
            unit_label,
            format!(
                "{} {}-{}",
                format_day_part(&unit.day_part),
                format_wall_time(unit.start_time),
                format_wall_time(unit.end_time),
            ),
        ]);
    }

    table
}

fn format_floor_ranges(floors: &[i32]) -> String {
    let mut sorted = floors.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return "-".to_owned();
    }

    let mut segments = Vec::new();
    let mut range_start = sorted[0];
    let mut range_end = sorted[0];

    for &floor in &sorted[1..] {
        if floor == range_end.saturating_add(1) {
            range_end = floor;
        } else {
            segments.push(format_single_floor_range(range_start, range_end));
            range_start = floor;
            range_end = floor;
        }
    }
    segments.push(format_single_floor_range(range_start, range_end));
    segments.join("、")
}

fn format_single_floor_range(start: i32, end: i32) -> String {
    if start == end {
        format!("{start} 层")
    } else {
        format!("{start} ~ {end} 层")
    }
}

// ---------------------------------------------------------------------------
// classrooms（严格 --input-json、并发分页、本地空闲筛选）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ResolvedClassroomsRequest {
    query: ClassroomQuery,
    campus_name: Option<String>,
    building_names: Vec<String>,
    page: Option<u32>,
    page_size: u32,
    concurrency: usize,
    free_units: Option<UnitRangeSpec>,
    free_between: Option<TimeRangeSpec>,
}

enum FetchedClassrooms {
    Page(ClassroomPage),
    All(Vec<ClassroomOccupancy>),
}

enum CatalogPlan {
    ResolveNames,
    RequireUnits,
    OptionalLabels,
    Skip,
}

impl ResolvedClassroomsRequest {
    fn catalog_plan(&self, format: OutputFormat) -> CatalogPlan {
        if self.campus_name.is_some() || !self.building_names.is_empty() {
            CatalogPlan::ResolveNames
        } else if self.free_units.is_some() {
            CatalogPlan::RequireUnits
        } else if matches!(
            format,
            OutputFormat::Table | OutputFormat::Plain | OutputFormat::Md
        ) {
            CatalogPlan::OptionalLabels
        } else {
            CatalogPlan::Skip
        }
    }
}

async fn run_classrooms(args: &EasClassroomsArgs, ctx: &mut AppContext<'_>) -> CliResult<()> {
    let effective_format = ctx.output.effective_format();
    let json_input = load_classrooms_input_json(args.input_json.as_deref(), ctx)?;
    let mut resolved = resolve_classrooms_request(args, json_input, ctx.today_shanghai())?;
    validate_classrooms_request(&resolved)?;

    let eas = ctx.eas_session().await?;

    let (catalog, fetched) = match resolved.catalog_plan(effective_format) {
        CatalogPlan::ResolveNames => {
            let loaded_catalog = eas.classroom_catalog().await?;
            apply_catalog_name_filters(&mut resolved, &loaded_catalog)?;
            let fetched = fetch_classroom_occupancies(eas.as_ref(), &resolved).await?;
            (Some(loaded_catalog), fetched)
        }
        CatalogPlan::RequireUnits => {
            let (loaded_catalog, fetched) = tokio::try_join!(
                eas.classroom_catalog(),
                fetch_classroom_occupancies(eas.as_ref(), &resolved),
            )?;
            (Some(loaded_catalog), fetched)
        }
        CatalogPlan::OptionalLabels => {
            let (loaded_catalog, fetched) = tokio::try_join!(
                async { Ok::<_, CliError>(eas.classroom_catalog().await.ok()) },
                fetch_classroom_occupancies(eas.as_ref(), &resolved),
            )?;
            (loaded_catalog, fetched)
        }
        CatalogPlan::Skip => {
            let fetched = fetch_classroom_occupancies(eas.as_ref(), &resolved).await?;
            (None, fetched)
        }
    };

    let mut free_windows = Vec::new();
    if let Some(unit_range) = resolved.free_units {
        let units = catalog.as_ref().map_or(&[][..], |cat| cat.units.as_slice());
        let window = resolve_unit_range_window(resolved.query.date, unit_range, units)?;
        free_windows.push(window);
    }
    if let Some(time_range) = resolved.free_between {
        let window = build_shanghai_window(resolved.query.date, time_range.start, time_range.end)?;
        free_windows.push(window);
    }

    let result_page = match fetched {
        FetchedClassrooms::Page(page) => {
            if free_windows.is_empty() {
                page
            } else {
                let filtered = filter_free_classrooms(page.items, &free_windows)?;
                wrap_filtered_classroom_page(filtered, resolved.page_size)
            }
        }
        FetchedClassrooms::All(items) => {
            let filtered = filter_free_classrooms(items, &free_windows)?;
            wrap_filtered_classroom_page(filtered, resolved.page_size)
        }
    };

    ctx.output.render(&result_page, |page| {
        build_classrooms_table(page, catalog.as_ref())
    })
}

async fn fetch_classroom_occupancies(
    eas: &dyn EasPort,
    resolved: &ResolvedClassroomsRequest,
) -> CliResult<FetchedClassrooms> {
    if let Some(page) = resolved.page {
        let req = ClassroomPageRequest {
            query: resolved.query.clone(),
            page,
            page_size: Some(resolved.page_size),
        };
        return Ok(FetchedClassrooms::Page(
            eas.classroom_occupancies_page(&req).await?,
        ));
    }
    let fetch_options = ClassroomFetchOptions {
        page_size: resolved.page_size,
        concurrency: resolved.concurrency,
    };
    Ok(FetchedClassrooms::All(
        eas.classroom_occupancies(&resolved.query, fetch_options)
            .await?,
    ))
}

fn load_classrooms_input_json(
    raw_spec: Option<&str>,
    ctx: &mut AppContext<'_>,
) -> CliResult<ClassroomsQueryInput> {
    let Some(spec) = raw_spec else {
        return Ok(ClassroomsQueryInput::default());
    };
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(CliError::invalid_input(
            "--input-json 不能为空",
            "请提供内联 JSON 对象、@文件路径 或 -（从标准输入读取）。",
        ));
    }

    let content = if trimmed == "-" {
        ctx.output.read_stdin_string("教室查询 JSON")?
    } else if let Some(path) = trimmed.strip_prefix('@') {
        let file_path = path.trim();
        if file_path.is_empty() {
            return Err(CliError::invalid_input(
                "--input-json 文件路径不能为空",
                "请在 @ 后指定有效的 JSON 文件路径，例如 --input-json @query.json。",
            ));
        }
        fs::read_to_string(file_path).map_err(|error| {
            CliError::invalid_input(
                format!("无法读取教室查询 JSON 文件 {file_path}：{error}"),
                "请确认文件路径存在且当前用户具备读取权限。",
            )
        })?
    } else {
        trimmed.to_owned()
    };

    serde_json::from_str::<ClassroomsQueryInput>(&content).map_err(|error| {
        CliError::invalid_input(
            format!("教室查询 JSON 解析失败：{error}"),
            "请检查 JSON 语法与 camelCase 字段名（不支持未定义的字段），可运行 zzu schema eas classrooms 查看参数结构。",
        )
        .with_next_commands(["zzu schema eas classrooms"])
    })
}

fn resolve_classrooms_request(
    args: &EasClassroomsArgs,
    input: ClassroomsQueryInput,
    today: Date,
) -> CliResult<ResolvedClassroomsRequest> {
    let date = args.date.or(input.date).unwrap_or(today);
    let campus_id = args.campus_id.or(input.campus_id);
    let campus_name = args
        .campus
        .as_deref()
        .or(input.campus.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let building_ids = if args.building_ids.is_empty() {
        input.building_ids
    } else {
        args.building_ids.clone()
    };
    let raw_building_names = if args.buildings.is_empty() {
        &input.buildings
    } else {
        &args.buildings
    };
    let building_names: Vec<String> = raw_building_names
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    let room_type_ids = if args.room_type_ids.is_empty() {
        input.room_type_ids
    } else {
        args.room_type_ids.clone()
    };
    let floors = if args.floors.is_empty() {
        input.floors
    } else {
        args.floors.clone()
    };
    let min_seats = args.min_seats.or(input.min_seats);
    let max_seats = args.max_seats.or(input.max_seats);
    let page = args.page.or(input.page);
    let page_size = args
        .page_size
        .or(input.page_size)
        .unwrap_or(DEFAULT_CLASSROOM_PAGE_SIZE);
    let concurrency = args
        .concurrency
        .or(input.concurrency)
        .unwrap_or(DEFAULT_CLASSROOM_CONCURRENCY);

    let free_units = match (args.free_units, input.free_units.as_deref()) {
        (Some(spec), _) => Some(spec),
        (None, Some(raw)) => Some(raw.parse::<UnitRangeSpec>().map_err(|message| {
            CliError::invalid_input(
                format!("freeUnits 参数无效：{message}"),
                "请使用正整数或节次区间，例如 \"3\" 或 \"1-2\"。",
            )
        })?),
        (None, None) => None,
    };

    let free_between = match (args.free_between, input.free_between.as_deref()) {
        (Some(spec), _) => Some(spec),
        (None, Some(raw)) => Some(raw.parse::<TimeRangeSpec>().map_err(|message| {
            CliError::invalid_input(
                format!("freeBetween 参数无效：{message}"),
                "请使用 HH:MM-HH:MM 格式，例如 \"08:00-09:40\"。",
            )
        })?),
        (None, None) => None,
    };

    Ok(ResolvedClassroomsRequest {
        query: ClassroomQuery {
            date,
            campus_id,
            building_ids,
            room_type_ids,
            floors,
            min_seats,
            max_seats,
        },
        campus_name,
        building_names,
        page,
        page_size,
        concurrency,
        free_units,
        free_between,
    })
}

fn validate_classrooms_request(resolved: &ResolvedClassroomsRequest) -> CliResult<()> {
    if let (Some(min), Some(max)) = (resolved.query.min_seats, resolved.query.max_seats)
        && min > max
    {
        return Err(CliError::invalid_input(
            "最小座位数不能大于最大座位数",
            "请调整 --min-seats 与 --max-seats，确保最小座位数小于或等于最大座位数。",
        ));
    }
    super::validate_pagination(resolved.page, Some(resolved.page_size))?;
    if resolved.concurrency == 0 {
        return Err(CliError::invalid_input(
            "并发请求数必须大于 0",
            "请为 --concurrency 指定正整数，或省略以使用默认值 8。",
        ));
    }

    Ok(())
}

fn apply_catalog_name_filters(
    resolved: &mut ResolvedClassroomsRequest,
    catalog: &ClassroomCatalog,
) -> CliResult<()> {
    if let Some(campus_name) = resolved.campus_name.as_deref() {
        let resolved_id = resolve_catalog_entry(
            campus_name,
            ("校区", "--campus-id"),
            catalog
                .campuses
                .iter()
                .map(|item| (item.id, item.name_zh.as_str(), item.code.as_str())),
        )?;
        if let Some(explicit_id) = resolved.query.campus_id
            && explicit_id != resolved_id
        {
            return Err(CliError::invalid_input(
                format!(
                    "--campus-id（{explicit_id}）与 --campus（{campus_name} -> ID {resolved_id}）指向不同校区"
                ),
                "请仅保留其中一项或确保两者指向同一校区。",
            ));
        }
        resolved.query.campus_id = Some(resolved_id);
    }

    for building_name in &resolved.building_names {
        let resolved_id = resolve_catalog_entry(
            building_name,
            ("教学楼", "--building-id"),
            catalog
                .buildings
                .iter()
                .filter(|item| {
                    resolved
                        .query
                        .campus_id
                        .is_none_or(|id| id == item.campus_id)
                })
                .map(|item| (item.id, item.name_zh.as_str(), item.code.as_str())),
        )?;
        if !resolved.query.building_ids.contains(&resolved_id) {
            resolved.query.building_ids.push(resolved_id);
        }
    }
    Ok(())
}

fn normalize_lookup_key(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

fn format_named_candidates<'a, I>(items: I) -> String
where
    I: IntoIterator<Item = (&'a str, i64)>,
{
    let all: Vec<String> = items
        .into_iter()
        .map(|(name, id)| format!("{name}（ID {id}）"))
        .collect();
    if all.is_empty() {
        return "无可用项".to_owned();
    }
    if all.len() <= MAX_CANDIDATE_PREVIEW {
        all.join("、")
    } else {
        format!(
            "{} 等共 {} 项",
            all[..MAX_CANDIDATE_PREVIEW].join("、"),
            all.len()
        )
    }
}

fn resolve_catalog_entry<'a>(
    query: &str,
    (kind, flag): (&str, &str),
    entries: impl Iterator<Item = (i64, &'a str, &'a str)>,
) -> CliResult<i64> {
    let query = query.trim();
    let all: Vec<_> = entries.collect();
    let mut matches: Vec<_> = all
        .iter()
        .filter(|(_, name, code)| name.trim() == query || code.trim().eq_ignore_ascii_case(query))
        .collect();
    if matches.is_empty() {
        let needle = normalize_lookup_key(query);
        matches.extend(all.iter().filter(|(_, name, code)| {
            normalize_lookup_key(name).contains(&needle)
                || normalize_lookup_key(code).contains(&needle)
        }));
    }
    match matches.as_slice() {
        [only] => Ok(only.0),
        [] => {
            let available = format_named_candidates(all.iter().map(|item| (item.1, item.0)));
            Err(CliError::not_found(
                format!("未找到名称匹配「{query}」的{kind}"),
                format!("可用{kind}：{available}。可执行 zzu eas classroom-catalog 查看完整目录。"),
            ))
        }
        many => {
            let candidates = format_named_candidates(many.iter().map(|item| (item.1, item.0)));
            Err(CliError::invalid_input(
                format!("{kind}名称「{query}」存在歧义，命中多个候选：{candidates}"),
                format!("请输入更精确的{kind}名称，或改用 {flag} 指定数字 ID。"),
            ))
        }
    }
    .map_err(|error| error.with_next_commands(["zzu eas classroom-catalog"]))
}

fn resolve_unit_range_window(
    date: Date,
    unit_range: UnitRangeSpec,
    units: &[CourseUnit],
) -> CliResult<(ZonedDateTime, ZonedDateTime)> {
    let start_unit = units
        .iter()
        .find(|unit| u32::from(unit.index) == unit_range.start);
    let end_unit = units
        .iter()
        .find(|unit| u32::from(unit.index) == unit_range.end);

    let (Some(start_unit), Some(end_unit)) = (start_unit, end_unit) else {
        let available = units
            .iter()
            .map(|unit| unit.index.to_string())
            .collect::<Vec<_>>()
            .join("、");
        let detail = if available.is_empty() {
            "标准作息目录中未返回任何节次定义".to_owned()
        } else {
            format!(
                "节次区间 {}-{} 超出标准作息范围（可用节次：{available}）",
                unit_range.start, unit_range.end
            )
        };
        return Err(CliError::invalid_input(
            detail,
            "请先执行 zzu eas classroom-catalog 查看可用作息节次序号。",
        )
        .with_next_commands(["zzu eas classroom-catalog"]));
    };

    build_shanghai_window(date, start_unit.start_time, end_unit.end_time)
}

fn build_shanghai_window(
    date: Date,
    start: Time,
    end: Time,
) -> CliResult<(ZonedDateTime, ZonedDateTime)> {
    if start >= end {
        return Err(CliError::invalid_input(
            "空闲筛选的结束时间必须晚于开始时间",
            "请检查 --free-units 或 --free-between 的起止时间顺序。",
        ));
    }
    let start_zoned = date
        .to_datetime(start)
        .in_tz("Asia/Shanghai")
        .map_err(|error| {
            CliError::new(
                ErrorCode::Decode,
                format!("构造上海时区开始时间失败：{error}"),
                "请检查日期与时间格式后重试。",
            )
        })?;
    let end_zoned = date
        .to_datetime(end)
        .in_tz("Asia/Shanghai")
        .map_err(|error| {
            CliError::new(
                ErrorCode::Decode,
                format!("构造上海时区结束时间失败：{error}"),
                "请检查日期与时间格式后重试。",
            )
        })?;
    Ok((start_zoned, end_zoned))
}

fn filter_free_classrooms(
    items: Vec<ClassroomOccupancy>,
    free_windows: &[(ZonedDateTime, ZonedDateTime)],
) -> CliResult<Vec<ClassroomOccupancy>> {
    if free_windows.is_empty() {
        return Ok(items);
    }
    let mut matched = Vec::with_capacity(items.len());
    for room in items {
        let mut is_free = true;
        for (start, end) in free_windows {
            if !room.is_free_between(start, end)? {
                is_free = false;
                break;
            }
        }
        if is_free {
            matched.push(room);
        }
    }
    Ok(matched)
}

fn wrap_filtered_classroom_page(items: Vec<ClassroomOccupancy>, page_size: u32) -> ClassroomPage {
    let total_items = u32::try_from(items.len()).unwrap_or(u32::MAX);
    ClassroomPage {
        items,
        page: 1,
        page_size,
        total_items,
        total_pages: 1,
    }
}

fn build_classrooms_table(page: &ClassroomPage, catalog: Option<&ClassroomCatalog>) -> HumanView {
    let building_names: HashMap<i64, &str> = catalog
        .map(|cat| {
            cat.buildings
                .iter()
                .map(|building| (building.id, building.name_zh.as_str()))
                .collect()
        })
        .unwrap_or_default();

    let mut table = HumanView::new(["教室 ID", "教室名称", "校区", "教学楼", "当日占用"])
        .with_preferred_columns([0, 1, 2, 3])
        .with_empty_message("当前条件下没有匹配的教室");

    for room in &page.items {
        let building_label = building_names.get(&room.building_id).map_or_else(
            || room.building_id.to_string(),
            |name| format!("{name}（{}）", room.building_id),
        );
        let occupations_text = if room.occupations.is_empty() {
            "全天空闲".to_owned()
        } else {
            room.occupations
                .iter()
                .map(|occ| {
                    let range = format_zoned_range(&occ.start_time, &occ.end_time);
                    let cleaned = strip_course_class_suffix(&occ.activity_name);
                    if cleaned.is_empty() {
                        format!("{range} {}", occ.activity_type)
                    } else {
                        format!("{range} {cleaned}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        table.push_row([
            room.id.to_string(),
            room.name_zh.clone(),
            room.campus_name_zh.clone(),
            building_label,
            occupations_text,
        ]);
    }
    table
}

fn strip_course_class_suffix(raw_name: &str) -> String {
    let trimmed = raw_name.trim();
    let (open_ch, close_ch) = if trimmed.ends_with(')') {
        ('(', ')')
    } else if trimmed.ends_with('）') {
        ('（', '）')
    } else {
        return trimmed.to_owned();
    };

    let without_close = &trimmed[..trimmed.len() - close_ch.len_utf8()];
    let Some(open_idx) = without_close.rfind(open_ch) else {
        return trimmed.to_owned();
    };
    let inner = without_close[open_idx + open_ch.len_utf8()..].trim();
    if is_course_class_code_noise(inner) {
        let prefix = without_close[..open_idx].trim_end();
        if !prefix.is_empty() {
            return prefix.to_owned();
        }
    }
    trimmed.to_owned()
}

fn is_course_class_code_noise(inner: &str) -> bool {
    let first_token = inner
        .split([',', '，', ';', '；', ' '])
        .next()
        .map_or("", str::trim);
    if first_token.is_empty() {
        return false;
    }
    let has_digit = first_token.chars().any(|ch| ch.is_ascii_digit());
    let has_hyphen = first_token.contains('-');
    let is_long_digits =
        first_token.len() >= 4 && first_token.chars().all(|ch| ch.is_ascii_digit());
    (has_digit && has_hyphen) || is_long_digits
}

// ---------------------------------------------------------------------------
// 通用中文格式化辅助纯函数
// ---------------------------------------------------------------------------

fn format_season(season: &SemesterSeason) -> &str {
    match season {
        SemesterSeason::Spring => "春季",
        SemesterSeason::Autumn => "秋季",
        SemesterSeason::Summer => "夏季",
        SemesterSeason::Winter => "冬季",
        SemesterSeason::Other(other) => other.as_str(),
    }
}

fn format_weekday(weekday: u8) -> &'static str {
    match weekday {
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        6 => "周六",
        7 => "周日",
        _ => "未知",
    }
}

fn format_civil_weekday(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Monday => "周一",
        Weekday::Tuesday => "周二",
        Weekday::Wednesday => "周三",
        Weekday::Thursday => "周四",
        Weekday::Friday => "周五",
        Weekday::Saturday => "周六",
        Weekday::Sunday => "周日",
    }
}

fn format_day_part(day_part: &DayPart) -> &str {
    match day_part {
        DayPart::Morning => "上午",
        DayPart::Noon => "中午",
        DayPart::Afternoon => "下午",
        DayPart::Evening => "晚上",
        DayPart::Other(other) => other.as_str(),
    }
}

fn format_completion_status(status: &CompletionStatus) -> &str {
    match status {
        CompletionStatus::Passed => "已通过",
        CompletionStatus::Failed => "未通过",
        CompletionStatus::InProgress => "修读中",
        CompletionStatus::NotTaken => "未修",
        CompletionStatus::Exempt => "免修",
        CompletionStatus::Other(other) => other.as_str(),
    }
}

fn format_wall_time(time: Time) -> String {
    format!("{:02}:{:02}", time.hour(), time.minute())
}

fn format_zoned_range(start: &ZonedDateTime, end: &ZonedDateTime) -> String {
    format!(
        "{:02}:{:02}-{:02}:{:02}",
        start.hour(),
        start.minute(),
        end.hour(),
        end.minute()
    )
}

fn format_number(value: f64) -> String {
    if (value - value.round()).abs() < 1e-6 {
        format!("{value:.0}")
    } else {
        let formatted = format!("{value:.2}");
        formatted
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

fn format_gpa(value: f64) -> String {
    format!("{value:.2}")
}

#[cfg(test)]
pub(super) mod tests {
    pub(in crate::cmd) fn seed_contract(harness: &TestHarness) {
        harness.stub.configure(|state| {
            let timetable = make_timetable();
            state.current_semester_result = Some(Ok(timetable.semester.clone()));
            state.semesters_result = Some(Ok(vec![timetable.semester.clone()]));
            state.timetable_result = Some(Ok(timetable));
            state.exams_result = Some(Ok(make_exams()));
            state.transcript_result = Some(Ok(make_transcript()));
            state.program_completion_result = Some(Ok(make_plan_courses_fixture()));
            state.classroom_catalog_result = Some(Ok(make_classroom_catalog()));
            state.classroom_all_result = Some(Ok(make_classroom_occupancies()));
        });
    }
    use std::num::NonZeroU32;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::{
        cli::{EasCommand, EasSubcommand, OutputFormat},
        error::{EXIT_INVALID_INPUT, EXIT_NOT_FOUND},
        session::test_util::TestHarness,
    };

    struct SemesterFixture<'a> {
        id: i64,
        start_date: &'a str,
        end_date: &'a str,
        is_sunday_start: bool,
        week_indices: &'a [u32],
    }

    fn make_semester(fixture: &SemesterFixture<'_>) -> Semester {
        serde_json::from_value(json!({
            "id": fixture.id,
            "code": format!("sem-{}", fixture.id),
            "nameZh": format!("2026-2027 学年第一学期（{}）", fixture.id),
            "nameEn": null,
            "schoolYear": "2026-2027",
            "season": "AUTUMN",
            "startDate": fixture.start_date,
            "endDate": fixture.end_date,
            "weekStartOnSunday": fixture.is_sunday_start,
            "countInTerm": true,
            "weekIndices": fixture.week_indices
        }))
        .expect("valid sample semester")
    }

    fn sample_timetable_classes() -> Value {
        json!([
            {
                "id": 1001,
                "code": "CS101-01",
                "origin": "regular",
                "course": {
                    "id": 10,
                    "code": "CS101",
                    "nameZh": "数据结构",
                    "credits": 4.0,
                    "periodInfo": {"total": 64.5, "weeks": 16.0, "periodsPerWeek": 4.5}
                },
                "teachers": [{"nameZh": "张老师"}],
                "scheduleState": "published"
            },
            {
                "id": 1002,
                "code": "CS102-01",
                "origin": "regular",
                "course": {
                    "id": 11,
                    "code": "CS102",
                    "nameZh": "操作系统实验",
                    "credits": 1.0,
                    "periodInfo": {"total": 16, "weeks": 8, "periodsPerWeek": 2}
                },
                "teachers": [{"nameZh": "李老师"}],
                "scheduleState": "published"
            },
            {
                "id": 1003,
                "code": "CS103-01",
                "origin": "regular",
                "course": {
                    "id": 12,
                    "code": "CS103",
                    "nameZh": "未排课研讨",
                    "credits": 1.0,
                    "periodInfo": {"total": 16}
                },
                "teachers": [{"nameZh": "王老师"}],
                "scheduleState": "unpublished"
            }
        ])
    }

    fn sample_timetable_sessions() -> Value {
        json!([
            {
                "classId": 1001,
                "scheduleGroupId": 5001,
                "weekIndex": 12,
                "date": "2026-11-26",
                "weekday": 4,
                "startTime": "2026-11-26T08:00:00+08:00[Asia/Shanghai]",
                "endTime": "2026-11-26T09:40:00+08:00[Asia/Shanghai]",
                "startUnit": 1,
                "endUnit": 2,
                "teachers": [{"nameZh": "张老师"}],
                "room": {
                    "id": 201,
                    "nameZh": "北核心 201",
                    "building": {"id": 20, "nameZh": "北核心教学楼", "code": "BHX"},
                    "campus": {"id": 2, "nameZh": "主校区", "code": "01"}
                },
                "kind": "theory",
                "state": "pending",
                "periods": 2
            },
            {
                "classId": 1002,
                "scheduleGroupId": 5002,
                "weekIndex": 12,
                "date": "2026-11-27",
                "weekday": 5,
                "startTime": "2026-11-27T16:00:00+08:00[Asia/Shanghai]",
                "endTime": "2026-11-27T17:40:00+08:00[Asia/Shanghai]",
                "startUnit": 7,
                "endUnit": 8,
                "teachers": [{"nameZh": "李老师"}],
                "customPlace": "计算机实验中心 305",
                "kind": "experiment",
                "experimentProject": {
                    "id": 9001,
                    "code": "EXP01",
                    "nameZh": "进程调度模拟",
                    "totalPeriods": 2.5
                }
            },
            {
                "classId": 1001,
                "scheduleGroupId": 5003,
                "weekIndex": 13,
                "date": "2026-12-04",
                "weekday": 5,
                "startTime": "2026-12-04T08:00:00+08:00[Asia/Shanghai]",
                "endTime": "2026-12-04T09:40:00+08:00[Asia/Shanghai]",
                "startUnit": 1,
                "endUnit": 2,
                "teachers": [{"nameZh": "张老师"}],
                "room": {
                    "id": 201,
                    "nameZh": "北核心 201",
                    "building": {"id": 20, "nameZh": "北核心教学楼", "code": "BHX"},
                    "campus": {"id": 2, "nameZh": "主校区", "code": "01"}
                },
                "kind": "theory",
                "state": "pending",
                "periods": 2
            }
        ])
    }

    fn make_timetable() -> Timetable {
        serde_json::from_value(json!({
            "semester": {
                "id": 194,
                "code": "2026-2027-1",
                "nameZh": "2026-2027学年第一学期",
                "schoolYear": "2026-2027",
                "season": "autumn",
                "startDate": "2026-09-07",
                "endDate": "2027-01-17",
                "weekStartOnSunday": false,
                "countInTerm": true,
                "weekIndices": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19]
            },
            "units": [
                {
                    "indexNo": 1, "nameZh": "1", "dayPart": "MORNING",
                    "segmentIndex": 1, "startTime": 800, "endTime": 845
                },
                {
                    "indexNo": 2, "nameZh": "2", "dayPart": "MORNING",
                    "segmentIndex": 1, "startTime": 855, "endTime": 940
                },
                {
                    "indexNo": 7, "nameZh": "7", "dayPart": "AFTERNOON",
                    "segmentIndex": 4, "startTime": 1600, "endTime": 1645
                },
                {
                    "indexNo": 8, "nameZh": "8", "dayPart": "AFTERNOON",
                    "segmentIndex": 4, "startTime": 1655, "endTime": 1740
                }
            ],
            "classes": sample_timetable_classes(),
            "sessions": sample_timetable_sessions()
        }))
        .expect("valid sample timetable")
    }

    fn make_classroom_catalog() -> ClassroomCatalog {
        serde_json::from_value(json!({
            "campuses": [
                {"id": 2, "code": "01", "nameZh": "主校区", "enabled": true}
            ],
            "buildings": [
                {"id": 20, "code": "BHX", "nameZh": "北核心教学楼", "campusId": 2, "enabled": true}
            ],
            "roomTypes": [
                {"id": 1, "code": "01", "nameZh": "多媒体教室", "enabled": true}
            ],
            "floors": [1, 2, 3],
            "units": [
                {
                    "indexNo": 1, "nameZh": "1", "dayPart": "MORNING",
                    "segmentIndex": 1, "startTime": 800, "endTime": 845
                },
                {
                    "indexNo": 2, "nameZh": "2", "dayPart": "MORNING",
                    "segmentIndex": 1, "startTime": 855, "endTime": 940
                },
                {
                    "indexNo": 3, "nameZh": "3", "dayPart": "MORNING",
                    "segmentIndex": 2, "startTime": 1010, "endTime": 1055
                },
                {
                    "indexNo": 4, "nameZh": "4", "dayPart": "MORNING",
                    "segmentIndex": 2, "startTime": 1105, "endTime": 1150
                }
            ]
        }))
        .expect("valid sample catalog")
    }

    fn make_classroom_occupancies() -> Vec<ClassroomOccupancy> {
        serde_json::from_value(json!([
            {
                "id": 301,
                "code": "BHX-101",
                "nameZh": "北核心 101",
                "buildingId": 20,
                "campusNameZh": "主校区",
                "occupations": [
                    {
                        "activityId": 1,
                        "activityType": "lesson",
                        "activityName": "高等数学",
                        "date": "2026-11-26",
                        "startTime": "2026-11-26T08:00:00+08:00[Asia/Shanghai]",
                        "endTime": "2026-11-26T09:40:00+08:00[Asia/Shanghai]",
                        "teacherName": "赵老师"
                    }
                ]
            },
            {
                "id": 302,
                "code": "BHX-102",
                "nameZh": "北核心 102",
                "buildingId": 20,
                "campusNameZh": "主校区",
                "occupations": [
                    {
                        "activityId": 2,
                        "activityType": "room_borrow",
                        "activityName": "讲座借用",
                        "date": "2026-11-26",
                        "startTime": "2026-11-26T09:40:00+08:00[Asia/Shanghai]",
                        "endTime": "2026-11-26T11:50:00+08:00[Asia/Shanghai]",
                        "teacherName": "钱老师"
                    }
                ]
            },
            {
                "id": 303,
                "code": "BHX-103",
                "nameZh": "北核心 103",
                "buildingId": 20,
                "campusNameZh": "主校区",
                "occupations": []
            }
        ]))
        .expect("valid sample classrooms")
    }

    #[test]
    fn offline_teaching_week_handles_monday_sunday_partial_and_out_of_range_boundaries() {
        // 周一起始且跨年（2026-09-07 为周一）。
        let weeks_19: Vec<u32> = (1..=19).collect();
        let monday_sem = make_semester(&SemesterFixture {
            id: 194,
            start_date: "2026-09-07",
            end_date: "2027-01-17",
            is_sunday_start: false,
            week_indices: &weeks_19,
        });
        assert_eq!(
            compute_teaching_week(&monday_sem, "2026-09-06".parse().expect("date")),
            None
        );
        assert_eq!(
            compute_teaching_week(&monday_sem, "2026-09-07".parse().expect("date")),
            Some(1)
        );
        assert_eq!(
            compute_teaching_week(&monday_sem, "2026-11-27".parse().expect("date")),
            Some(12)
        );
        assert_eq!(
            compute_teaching_week(&monday_sem, "2027-01-04".parse().expect("date")),
            Some(18)
        );
        assert_eq!(
            compute_teaching_week(&monday_sem, "2027-01-17".parse().expect("date")),
            Some(19)
        );
        assert_eq!(
            compute_teaching_week(&monday_sem, "2027-01-18".parse().expect("date")),
            None
        );

        // 周日起始且首周不满 7 天（2026-09-05 为周六 -> 第 1 周仅周六，2026-09-06 周日进入第 2 周）。
        let sunday_sem = make_semester(&SemesterFixture {
            id: 201,
            start_date: "2026-09-05",
            end_date: "2026-09-20",
            is_sunday_start: true,
            week_indices: &[1, 2, 4],
        });
        assert_eq!(
            compute_teaching_week(&sunday_sem, "2026-09-05".parse().expect("date")),
            Some(1)
        );
        assert_eq!(
            compute_teaching_week(&sunday_sem, "2026-09-06".parse().expect("date")),
            Some(2)
        );
        assert_eq!(
            compute_teaching_week(&sunday_sem, "2026-09-12".parse().expect("date")),
            Some(2)
        );
        assert_eq!(
            compute_teaching_week(&sunday_sem, "2026-09-13".parse().expect("date")),
            Some(4)
        );
        // 第 4 个周槽超出 weekIndices 长度（3），应返回 None。
        assert_eq!(
            compute_teaching_week(&sunday_sem, "2026-09-20".parse().expect("date")),
            None
        );
    }

    #[tokio::test]
    async fn current_semester_outputs_shanghai_today_and_computed_week() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        let weeks_19: Vec<u32> = (1..=19).collect();
        let semester = make_semester(&SemesterFixture {
            id: 194,
            start_date: "2026-09-07",
            end_date: "2027-01-17",
            is_sunday_start: false,
            week_indices: &weeks_19,
        });
        harness.stub.configure(|state| {
            state.current_semester_result = Ok(semester).into();
        });
        let stdout = harness.stdout.clone();
        let stderr = harness.stderr.clone();
        let mut ctx = harness.context();

        let cmd = EasCommand {
            subcommand: EasSubcommand::CurrentSemester,
        };
        run(&cmd, &mut ctx)
            .await
            .expect("current-semester succeeds");

        let parsed: Value = serde_json::from_str(&stdout.text()).expect("valid json");
        assert_eq!(parsed["semester"]["id"], 194);
        assert_eq!(parsed["today"], "2026-11-26");
        assert_eq!(parsed["currentWeek"], 12);
        assert_eq!(stderr.text(), "");
    }

    #[tokio::test]
    async fn timetable_today_and_week_slices_prune_unreferenced_classes_and_keep_units() {
        let today: Date = "2026-11-26".parse().unwrap();
        for conflicting in [
            EasTimetableArgs {
                is_today: true,
                is_tomorrow: true,
                ..Default::default()
            },
            EasTimetableArgs {
                is_today: true,
                week: Some(WeekSelector::Current),
                ..Default::default()
            },
            EasTimetableArgs {
                date: Some(today),
                is_full: true,
                ..Default::default()
            },
        ] {
            let err = resolve_timetable_slice(&conflicting, today).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidInput, "{conflicting:?}");
        }
        // TestHarness 默认时钟为 2026-11-26 12:00:00 +08:00（第 12 周周四）。
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.timetable_result = Some(Ok(make_timetable()));
        });
        let stub = harness.stub.clone();
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let today_cmd = EasCommand {
            subcommand: EasSubcommand::Timetable(EasTimetableArgs {
                semester_id: Some(194),
                is_no_experiments: true,
                is_today: true,
                ..EasTimetableArgs::default()
            }),
        };
        run(&today_cmd, &mut ctx)
            .await
            .expect("timetable --today succeeds");

        let parsed: Timetable = serde_json::from_str(&stdout.text()).expect("valid timetable json");
        assert_eq!(parsed.sessions.len(), 1);
        assert_eq!(parsed.sessions[0].date.to_string(), "2026-11-26");
        assert_eq!(parsed.classes.len(), 1);
        assert_eq!(parsed.classes[0].id, 1001);
        assert_eq!(parsed.units.len(), 4);

        {
            let state = stub.state().lock().expect("lock stub");
            assert_eq!(state.timetable_calls.len(), 1);
            assert_eq!(state.timetable_calls[0].0, Some(194));
            assert!(!state.timetable_calls[0].1.include_experiments);
        }

        // 测试 --week current（应命中第 12 周的 2 场课，排除未排课教学班 1003）。
        stdout.clear();
        let week_cmd = EasCommand {
            subcommand: EasSubcommand::Timetable(EasTimetableArgs {
                week: Some(WeekSelector::Current),
                ..EasTimetableArgs::default()
            }),
        };
        run(&week_cmd, &mut ctx)
            .await
            .expect("timetable --week current succeeds");

        let week_parsed: Timetable =
            serde_json::from_str(&stdout.text()).expect("valid week timetable");
        assert_eq!(week_parsed.sessions.len(), 2);
        assert_eq!(week_parsed.classes.len(), 2);
        assert!(week_parsed.classes.iter().all(|c| c.id != 1003));
        assert_eq!(week_parsed.units.len(), 4);

        // 测试 --tomorrow（2026-11-27，命中实验课 1002）。
        stdout.clear();
        let tomorrow_cmd = EasCommand {
            subcommand: EasSubcommand::Timetable(EasTimetableArgs {
                is_tomorrow: true,
                ..EasTimetableArgs::default()
            }),
        };
        run(&tomorrow_cmd, &mut ctx)
            .await
            .expect("timetable --tomorrow succeeds");
        let tomorrow_parsed: Timetable =
            serde_json::from_str(&stdout.text()).expect("valid tomorrow timetable");
        assert_eq!(tomorrow_parsed.sessions.len(), 1);
        assert_eq!(tomorrow_parsed.classes[0].id, 1002);

        // 测试假期日期执行 --week current 返回空 sessions 与空 classes，同时保留完整 units。
        let holiday_sliced = slice_timetable(
            make_timetable(),
            TimetableSlice::Week(WeekSelector::Current),
            "2027-02-01".parse().expect("holiday date"),
        );
        assert_eq!(holiday_sliced.sessions, Vec::new());
        assert_eq!(holiday_sliced.classes, Vec::new());
        assert_eq!(holiday_sliced.units.len(), 4);
    }

    #[tokio::test]
    async fn timetable_ics_export_supports_slice_alarms_and_calendar_name() {
        let mut harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_format(OutputFormat::Ics);
        harness.stub.configure(|state| {
            state.timetable_result = Some(Ok(make_timetable()));
        });
        let stdout = harness.stdout.clone();
        let stderr = harness.stderr.clone();
        let stub = harness.stub.clone();
        let mut ctx = harness.context();

        let cmd = EasCommand {
            subcommand: EasSubcommand::Timetable(EasTimetableArgs {
                week: Some(WeekSelector::Number(NonZeroU32::new(13).expect("non-zero"))),
                alarm_minutes: vec![15],
                calendar_name: Some("第 13 周课表".to_owned()),
                ..EasTimetableArgs::default()
            }),
        };
        run(&cmd, &mut ctx)
            .await
            .expect("timetable -f ics succeeds");

        let unfolded = stdout.text().replace("\r\n ", "");
        assert!(unfolded.contains("BEGIN:VCALENDAR"));
        assert!(unfolded.contains("X-WR-CALNAME:第 13 周课表"));
        assert_eq!(unfolded.matches("BEGIN:VEVENT").count(), 1);
        assert_eq!(unfolded.matches("BEGIN:VALARM").count(), 1);
        assert!(unfolded.contains("SUMMARY:数据结构"));
        assert!(unfolded.contains("TRIGGER;RELATED=START:-PT900S"));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("semester.ics");
        stub.configure(|state| state.timetable_result = Some(Ok(make_timetable())));
        stdout.clear();
        run_timetable(
            &EasTimetableArgs {
                output_file: Some(path.clone()),
                is_full: true,
                ..Default::default()
            },
            &mut ctx,
        )
        .await
        .unwrap();
        assert!(
            std::fs::read_to_string(path)
                .unwrap()
                .contains("BEGIN:VCALENDAR")
        );
        assert_eq!(stdout.bytes(), [] as [u8; 0]);
        assert_eq!(stderr.text(), "");
    }

    fn make_transcript() -> Transcript {
        serde_json::from_value(json!({
            "gpa": 3.85,
            "rank": {"rank": 5, "total": 120},
            "grades": [
                {
                    "semester": {
                        "id": 194, "code": "2026-2027-1", "nameZh": "2026秋",
                        "schoolYear": "2026-2027", "season": "autumn",
                        "startDate": "2026-09-07", "endDate": "2027-01-17"
                    },
                    "courseCode": "CS101",
                    "courseNameZh": "数据结构",
                    "credits": 4.0,
                    "finalScore": "92",
                    "gradePoint": 4.0,
                    "isPassed": true,
                    "isPublished": true,
                    "isRetake": false,
                    "state": "normal"
                },
                {
                    "semester": {
                        "id": 180, "code": "2025-2026-2", "nameZh": "2026春",
                        "schoolYear": "2025-2026", "season": "spring",
                        "startDate": "2026-02-23", "endDate": "2026-07-05"
                    },
                    "courseCode": "MATH102",
                    "courseNameZh": "线性代数",
                    "credits": 3.0,
                    "finalScore": null,
                    "gradePoint": null,
                    "isPassed": null,
                    "isPublished": true,
                    "isRetake": false,
                    "state": "evaluation_required"
                }
            ]
        }))
        .expect("valid sample transcript")
    }
    #[tokio::test]
    async fn grades_filters_by_semester_id_while_preserving_top_level_gpa_and_rank() {
        let transcript = make_transcript();

        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.transcript_result = Some(Ok(transcript));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = EasCommand {
            subcommand: EasSubcommand::Grades(EasGradesArgs {
                semester_id: Some(194),
            }),
        };
        run(&cmd, &mut ctx).await.expect("grades succeeds");

        let parsed: Transcript =
            serde_json::from_str(&stdout.text()).expect("valid transcript json");
        assert_eq!(parsed.gpa, Some(3.85));
        assert_eq!(parsed.rank.map(|r| (r.rank, r.total)), Some((5, 120)));
        assert_eq!(parsed.grades.len(), 1);
        assert_eq!(parsed.grades[0].course_code, "CS101");
    }

    fn make_exams() -> Vec<Exam> {
        serde_json::from_value(json!([
            {
                "id": 1,
                "courseNameZh": "数据结构",
                "examType": {"id": 1, "code": "01", "nameZh": "期末考试"},
                "date": "2027-01-08",
                "weekday": 5,
                "startTime": "2027-01-08T14:30:00+08:00[Asia/Shanghai]",
                "endTime": "2027-01-08T16:30:00+08:00[Asia/Shanghai]",
                "place": "主校区 北核心 201",
                "seatNumber": "18"
            },
            {
                "id": 2,
                "courseNameZh": "形势与政策",
                "date": null,
                "startTime": null,
                "endTime": null,
                "place": null
            }
        ]))
        .expect("valid sample exams")
    }
    #[tokio::test]
    async fn exams_handles_scheduled_and_unscheduled_entries_in_table_and_json() {
        let exams = make_exams();

        let mut harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_format(OutputFormat::Md);
        harness.stub.configure(|state| {
            state.exams_result = Some(Ok(exams));
        });
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = EasCommand {
            subcommand: EasSubcommand::Exams,
        };
        run(&cmd, &mut ctx).await.expect("exams table succeeds");
        let rendered = stdout.text();
        assert!(rendered.contains("数据结构"));
        assert!(rendered.contains("14:30-16:30"));
        assert!(rendered.contains("形势与政策"));
        assert!(rendered.contains("待定"));
    }

    #[test]
    fn plan_table_flattens_module_hierarchy_and_computes_credit_deficits() {
        let completions: Vec<ProgramCompletion> = serde_json::from_value(json!([
            {
                "cultivateType": {"id": 1, "code": "01", "nameZh": "主修"},
                "requiredCredits": 160.0,
                "requiredModuleCount": 2,
                "modules": [
                    {
                        "kind": {"id": 10, "code": "04", "nameZh": "必修课"},
                        "requiredCredits": 120.0,
                        "requiredCourseCount": 0,
                        "requiredSubModuleCount": 1,
                        "passedCredits": 80.0,
                        "takingCredits": 16.0,
                        "exemptCredits": 0.0,
                        "status": "in_progress",
                        "children": [
                            {
                                "kind": {"id": 11, "code": "0401", "nameZh": "学科基础"},
                                "requiredCredits": 40.0,
                                "requiredCourseCount": 2,
                                "requiredSubModuleCount": 0,
                                "passedCredits": 40.0,
                                "takingCredits": 0.0,
                                "exemptCredits": 0.0,
                                "status": "passed",
                                "children": [],
                                "courses": []
                            }
                        ],
                        "courses": []
                    }
                ],
                "outOfPlanCourses": []
            }
        ]))
        .expect("valid sample completion");

        let spec = build_plan_table(&completions, false);
        assert_eq!(spec.rows[0][6], "在修 16 学分（计划外 0 门）");
        assert!(
            spec.rows
                .iter()
                .any(|row| { row[1] == "必修课" && row[6] == "未修满（差 40 学分）" })
        );
        assert!(
            spec.rows
                .iter()
                .any(|row| row[1] == "└─ 学科基础" && row[6] == "已修满")
        );
    }

    #[tokio::test]
    async fn unscoped_classrooms_fetches_all_pages_and_filters_free_units() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.classroom_catalog_result = Some(Ok(make_classroom_catalog()));
            state.classroom_all_result = Some(Ok(make_classroom_occupancies()));
        });
        let stub = harness.stub.clone();
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        // 第 1-2 节对应 [08:00, 09:40)：
        // 301 在 [08:00, 09:40) 被占（排除）；
        // 302 在 [09:40, 11:50) 被占（半开区间边界贴合，不冲突 -> 保留）；
        // 303 全天空闲（保留）。
        let cmd = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                free_units: Some(UnitRangeSpec { start: 1, end: 2 }),
                ..EasClassroomsArgs::default()
            }),
        };
        run(&cmd, &mut ctx)
            .await
            .expect("classrooms --free-units succeeds");

        let page: ClassroomPage =
            serde_json::from_str(&stdout.text()).expect("valid ClassroomPage");
        assert_eq!(page.page, 1);
        assert_eq!(page.total_pages, 1);
        assert_eq!(page.page_size, DEFAULT_CLASSROOM_PAGE_SIZE);
        assert_eq!(page.total_items, 2);
        let ids: Vec<i64> = page.items.iter().map(|room| room.id).collect();
        assert_eq!(ids, vec![302, 303]);

        let state = stub.state().lock().expect("lock stub");
        assert_eq!(state.classroom_all_calls.len(), 1);
        let (query, options) = &state.classroom_all_calls[0];
        assert!(query.campus_id.is_none());
        assert_eq!(query.building_ids, Vec::<i64>::new());
        assert_eq!(options.page_size, 44);
        assert_eq!(options.concurrency, 8);
        assert_eq!(state.classroom_page_calls, Vec::new());
    }

    #[tokio::test]
    async fn classrooms_free_between_filters_single_page_and_resets_pagination_metadata() {
        let mut harness = TestHarness::new().with_logged_in_account("202400000001");
        harness.stub.configure(|state| {
            state.classroom_page_result = Some(Ok(ClassroomPage {
                items: make_classroom_occupancies(),
                page: 2,
                page_size: 44,
                total_items: 100,
                total_pages: 3,
            }));
        });
        let stub = harness.stub.clone();
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        // [10:00, 11:00) 与 302（09:40-11:50）重叠，仅保留 301 与 303。
        let cmd = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                page: Some(2),
                free_between: Some("10:00-11:00".parse().expect("valid time range")),
                ..EasClassroomsArgs::default()
            }),
        };
        run(&cmd, &mut ctx)
            .await
            .expect("single page free-between succeeds");

        let page: ClassroomPage =
            serde_json::from_str(&stdout.text()).expect("valid ClassroomPage");
        assert_eq!(page.page, 1);
        assert_eq!(page.total_pages, 1);
        assert_eq!(page.total_items, 2);
        let ids: Vec<i64> = page.items.iter().map(|room| room.id).collect();
        assert_eq!(ids, vec![301, 303]);

        {
            let state = stub.state().lock().expect("lock stub");
            assert_eq!(state.classroom_page_calls.len(), 1);
            assert_eq!(state.classroom_page_calls[0].page, 2);
            assert_eq!(state.classroom_page_calls[0].page_size, Some(44));
        }

        // 同时指定 --free-units 1-2 [08:00, 09:40) 与 --free-between 10:00-11:00 时取两者交集（仅 303 空闲）。
        stub.configure(|s| {
            s.classroom_catalog_result = Some(Ok(make_classroom_catalog()));
            s.classroom_all_result = Some(Ok(make_classroom_occupancies()));
        });
        stdout.clear();
        run(
            &EasCommand {
                subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                    free_units: Some(UnitRangeSpec { start: 1, end: 2 }),
                    free_between: Some("10:00-11:00".parse().unwrap()),
                    ..EasClassroomsArgs::default()
                }),
            },
            &mut ctx,
        )
        .await
        .expect("intersected free windows succeed");
        let both_page: ClassroomPage = serde_json::from_str(&stdout.text()).unwrap();
        let both_ids: Vec<i64> = both_page.items.iter().map(|room| room.id).collect();
        assert_eq!(both_ids, vec![303]);
    }

    #[tokio::test]
    async fn classrooms_input_json_rejects_unknown_fields_and_supports_stdin_and_file() {
        // 1. 未知字段立即拦截并返回退出码 2。
        let mut bad_harness = TestHarness::new().with_logged_in_account("202400000001");
        let bad_stub = bad_harness.stub.clone();
        let bad_stdout = bad_harness.stdout.clone();
        let mut bad_ctx = bad_harness.context();

        let bad_cmd = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                input_json: Some(r#"{"campusId":2,"unknownKey":true}"#.to_owned()),
                ..EasClassroomsArgs::default()
            }),
        };
        let err = run(&bad_cmd, &mut bad_ctx)
            .await
            .expect_err("unknown field in --input-json must fail");
        assert_eq!(err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(err.code(), ErrorCode::InvalidInput);
        assert_eq!(bad_stdout.text(), "");
        assert_eq!(bad_stub.state().lock().expect("lock stub").login_calls, 0);

        // 2. 通过 `-` 从标准输入读取 JSON，且命令行显式参数可覆盖 JSON 中同名字段。
        let stdin_payload =
            br#"{"campusId":2,"buildingIds":[20],"minSeats":30,"freeBetween":"08:00-09:40"}"#;
        let mut stdin_harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_stdin(stdin_payload.as_slice());
        stdin_harness.stub.configure(|state| {
            state.classroom_all_result = Some(Ok(make_classroom_occupancies()));
        });
        let stdin_stub = stdin_harness.stub.clone();
        let stdin_stdout = stdin_harness.stdout.clone();
        let mut stdin_ctx = stdin_harness.context();

        let stdin_cmd = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                campus_id: Some(9),
                input_json: Some("-".to_owned()),
                ..EasClassroomsArgs::default()
            }),
        };
        run(&stdin_cmd, &mut stdin_ctx)
            .await
            .expect("stdin --input-json succeeds");

        let page: ClassroomPage =
            serde_json::from_str(&stdin_stdout.text()).expect("valid ClassroomPage");
        assert_eq!(page.total_items, 2);
        {
            let state = stdin_stub.state().lock().expect("lock stub");
            assert_eq!(state.classroom_all_calls[0].0.campus_id, Some(9));
            assert_eq!(state.classroom_all_calls[0].0.building_ids, vec![20]);
            assert_eq!(state.classroom_all_calls[0].0.min_seats, Some(30));
        }

        // 3. 通过 `@path` 从文件读取 JSON。
        let temp_dir = TempDir::new().expect("temp dir");
        let json_path = temp_dir.path().join("classrooms_query.json");
        fs::write(&json_path, r#"{"date":"2026-12-01"}"#).expect("write query json");

        let mut file_harness = TestHarness::new().with_logged_in_account("202400000001");
        file_harness.stub.configure(|state| {
            state.classroom_all_result = Some(Ok(Vec::new()));
        });
        let file_stub = file_harness.stub.clone();
        let mut file_ctx = file_harness.context();

        let file_cmd = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                input_json: Some(format!("@{}", json_path.display())),
                ..EasClassroomsArgs::default()
            }),
        };
        run(&file_cmd, &mut file_ctx)
            .await
            .expect("@file --input-json succeeds");

        let file_state = file_stub.state().lock().expect("lock stub");
        assert_eq!(
            file_state.classroom_all_calls[0].0.date.to_string(),
            "2026-12-01"
        );
    }

    #[tokio::test]
    async fn classrooms_rejects_out_of_range_free_units_and_inverted_seat_bounds() {
        let mut seat_harness = TestHarness::new().with_logged_in_account("202400000001");
        let mut seat_ctx = seat_harness.context();
        let bad_seats = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                campus_id: Some(2),
                min_seats: Some(100),
                max_seats: Some(50),
                ..EasClassroomsArgs::default()
            }),
        };
        let seat_err = run(&bad_seats, &mut seat_ctx)
            .await
            .expect_err("inverted seats must fail");
        assert_eq!(seat_err.exit_code(), EXIT_INVALID_INPUT);

        let mut unit_harness = TestHarness::new().with_logged_in_account("202400000001");
        unit_harness.stub.configure(|state| {
            state.classroom_catalog_result = Some(Ok(make_classroom_catalog()));
        });
        let mut unit_ctx = unit_harness.context();
        let bad_units = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                campus_id: Some(2),
                free_units: Some(UnitRangeSpec { start: 1, end: 12 }),
                ..EasClassroomsArgs::default()
            }),
        };
        let unit_err = run(&bad_units, &mut unit_ctx)
            .await
            .expect_err("out-of-range free-units must fail");
        assert_eq!(unit_err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(
            unit_err.envelope().next_commands,
            vec!["zzu eas classroom-catalog"]
        );
    }

    #[test]
    fn timetable_tables_dedup_place_and_adapt_columns_for_day_and_week_slices() {
        let mut timetable = make_timetable();
        // 构造教学楼前缀重复（北3 + 北3_411）与非重复（生物馆 + 生_201）两条记录。
        let first_room = timetable.sessions[0].room.as_mut().expect("room present");
        first_room.building.name_zh = "北3".to_owned();
        first_room.name_zh = "北3_411".to_owned();

        let third_room = timetable.sessions[2].room.as_mut().expect("room present");
        third_room.building.name_zh = "生物馆".to_owned();
        third_room.name_zh = "生_201".to_owned();

        let today: Date = "2026-11-26".parse().expect("valid date");
        let day_sliced = slice_timetable(timetable.clone(), TimetableSlice::Date(today), today);
        let day_spec = build_timetable_table(&day_sliced, TimetableSlice::Date(today), today);
        assert_eq!(
            day_spec.title.as_deref(),
            Some("2026-11-26 周四（2026-2027-1 第 12 周）")
        );
        assert_eq!(
            day_spec.headers,
            vec!["节次", "时间", "课程", "类型", "教师", "地点"]
        );
        assert_eq!(day_spec.preferred_columns, vec![0, 1, 3, 4]);
        assert_eq!(day_spec.rows[0][5], "主校区 北3_411");

        // 非前缀重复（生物馆 + 生_201）保留完整层级。
        assert_eq!(
            format_session_place(&timetable.sessions[2]),
            "主校区 生物馆 生_201"
        );

        let week_slice = TimetableSlice::Week(WeekSelector::Current);
        let week_sliced = slice_timetable(timetable, week_slice, today);
        let week_spec = build_timetable_table(&week_sliced, week_slice, today);
        assert_eq!(week_spec.title.as_deref(), Some("2026-2027-1 第 12 周"));
        assert_eq!(
            week_spec.headers,
            vec!["日期", "节次", "时间", "课程", "类型", "教师", "地点"]
        );
        assert_eq!(week_spec.rows[0][0], "11-26 周四");
        assert_eq!(week_spec.rows[1][0], "11-27 周五");
    }

    #[test]
    fn semesters_table_omits_duplicate_name_column_when_code_equals_name() {
        let mut same_sem = make_semester(&SemesterFixture {
            id: 194,
            start_date: "2026-09-07",
            end_date: "2027-01-17",
            is_sunday_start: false,
            week_indices: &[1, 2],
        });
        same_sem.code = "2026-2027-1".to_owned();
        same_sem.name_zh = "2026-2027-1".to_owned();

        let compact = build_semesters_table(&[same_sem]);
        assert_eq!(
            compact.headers,
            vec!["ID", "学期", "学年", "季节", "起止日期", "周数"]
        );

        let distinct = build_semesters_table(&[make_semester(&SemesterFixture {
            id: 194,
            start_date: "2026-09-07",
            end_date: "2027-01-17",
            is_sunday_start: false,
            week_indices: &[1, 2],
        })]);
        assert_eq!(
            distinct.headers,
            vec!["ID", "代码", "学期名称", "学年", "季节", "起止日期", "周数"]
        );
    }

    #[test]
    fn classroom_catalog_compresses_floors_and_avoids_duplicate_unit_labels() {
        assert_eq!(
            format_floor_ranges(&(1..=20).collect::<Vec<_>>()),
            "1 ~ 20 层"
        );
        assert_eq!(
            format_floor_ranges(&[1, 2, 3, 5, 7, 8]),
            "1 ~ 3 层、5 层、7 ~ 8 层"
        );
        assert_eq!(format_floor_ranges(&[4]), "4 层");

        let mut catalog = make_classroom_catalog();
        catalog.floors = (1..=20).collect();
        catalog.units[0].name_zh = "第 1 节".to_owned();
        let spec = build_classroom_catalog_table(&catalog);

        let floor_row = spec
            .rows
            .iter()
            .find(|row| row[0] == "楼层")
            .expect("floor row exists");
        assert_eq!(floor_row[2], "1 ~ 20 层");
        assert_eq!(floor_row[3], "共 20 层");

        let unit_rows: Vec<&Vec<String>> = spec
            .rows
            .iter()
            .filter(|row| row[0] == "作息节次")
            .collect();
        assert_eq!(unit_rows[0][1], "1");
        assert_eq!(unit_rows[0][2], "第 1 节");
        // 纯数字 name_zh（如 "2"）应规范化为 "第 2 节"，避免 "2 | 2" 重复。
        assert_eq!(unit_rows[1][1], "2");
        assert_eq!(unit_rows[1][2], "第 2 节");
    }

    fn make_multi_campus_catalog() -> ClassroomCatalog {
        serde_json::from_value(json!({
            "campuses": [
                {"id": 2, "code": "01", "nameZh": "主校区", "enabled": true},
                {"id": 3, "code": "02", "nameZh": "南校区", "enabled": true}
            ],
            "buildings": [
                {"id": 5, "code": "B1", "nameZh": "北1", "campusId": 2, "enabled": true},
                {"id": 6, "code": "B2", "nameZh": "北2", "campusId": 2, "enabled": true},
                {"id": 7, "code": "SB1", "nameZh": "北1", "campusId": 3, "enabled": true}
            ],
            "roomTypes": [],
            "floors": [1, 2],
            "units": [
                {
                    "indexNo": 1, "nameZh": "第 1 节", "dayPart": "MORNING",
                    "segmentIndex": 1, "startTime": 800, "endTime": 845
                },
                {
                    "indexNo": 2, "nameZh": "第 2 节", "dayPart": "MORNING",
                    "segmentIndex": 1, "startTime": 855, "endTime": 940
                }
            ]
        }))
        .expect("valid multi-campus catalog")
    }

    fn make_noisy_classroom_occupancies() -> Vec<ClassroomOccupancy> {
        serde_json::from_value(json!([
            {
                "id": 396,
                "code": "1800436749789433856",
                "nameZh": "北1_102",
                "buildingId": 5,
                "campusNameZh": "主校区",
                "occupations": [
                    {
                        "activityId": 1,
                        "activityType": "lesson",
                        "activityName": "课程：大学生职业生涯规划与就业指导(416001-288, 张三)",
                        "date": "2026-11-26",
                        "startTime": "2026-11-26T14:00:00+08:00[Asia/Shanghai]",
                        "endTime": "2026-11-26T15:40:00+08:00[Asia/Shanghai]"
                    },
                    {
                        "activityId": 2,
                        "activityType": "lesson",
                        "activityName": "高等数学(上)(202601-02)",
                        "date": "2026-11-26",
                        "startTime": "2026-11-26T16:00:00+08:00[Asia/Shanghai]",
                        "endTime": "2026-11-26T17:40:00+08:00[Asia/Shanghai]"
                    }
                ]
            }
        ]))
        .expect("valid sample occupancy")
    }

    #[tokio::test]
    async fn classrooms_name_lookup_resolves_and_slims_table() {
        let mut harness = TestHarness::new()
            .with_logged_in_account("202400000001")
            .with_format(OutputFormat::Table);
        harness.stub.configure(|state| {
            state.classroom_catalog_result = Some(Ok(make_multi_campus_catalog()));
            state.classroom_all_result = Some(Ok(make_noisy_classroom_occupancies()));
        });
        let stub = harness.stub.clone();
        let stdout = harness.stdout.clone();
        let mut ctx = harness.context();

        let cmd = EasCommand {
            subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                campus: Some("主校区".to_owned()),
                buildings: vec!["北1".to_owned()],
                free_units: Some(UnitRangeSpec { start: 1, end: 2 }),
                ..EasClassroomsArgs::default()
            }),
        };
        run(&cmd, &mut ctx)
            .await
            .expect("classrooms by chinese name succeeds");

        {
            let state = stub.state().lock().expect("lock stub");
            assert_eq!(state.classroom_all_calls[0].0.campus_id, Some(2));
            assert_eq!(state.classroom_all_calls[0].0.building_ids, vec![5]);
        }
        let table_text = stdout.text();
        assert!(!table_text.contains("1800436749789433856"));
        assert!(table_text.contains("北1（5）"));
        assert!(table_text.contains("大学生职业生涯规划与就业指导"));
        assert!(!table_text.contains("416001-288"));
        assert!(table_text.contains("高等数学(上)"));
        assert!(!table_text.contains("202601-02"));
    }

    #[tokio::test]
    async fn classrooms_name_lookup_reports_not_found_and_ambiguity() {
        let catalog = make_multi_campus_catalog();

        // 1. 无匹配名称返回退出码 7（not_found）并在 remediation 列出可用候选。
        let mut nf_harness = TestHarness::new().with_logged_in_account("202400000001");
        nf_harness.stub.configure(|state| {
            state.classroom_catalog_result = Some(Ok(catalog.clone()));
        });
        let mut nf_ctx = nf_harness.context();
        let nf_err = run(
            &EasCommand {
                subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                    campus: Some("不存在校区".to_owned()),
                    ..EasClassroomsArgs::default()
                }),
            },
            &mut nf_ctx,
        )
        .await
        .expect_err("unknown campus must return not_found");
        assert_eq!(nf_err.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(nf_err.code(), ErrorCode::NotFound);
        assert!(nf_err.envelope().remediation.contains("主校区（ID 2）"));

        // 2. 不指定校区时 "北1" 跨校区重名返回退出码 2（invalid_input）并列出候选。
        let mut amb_harness = TestHarness::new().with_logged_in_account("202400000001");
        amb_harness.stub.configure(|state| {
            state.classroom_catalog_result = Some(Ok(catalog));
        });
        let mut amb_ctx = amb_harness.context();
        let amb_err = run(
            &EasCommand {
                subcommand: EasSubcommand::Classrooms(EasClassroomsArgs {
                    buildings: vec!["北1".to_owned()],
                    ..EasClassroomsArgs::default()
                }),
            },
            &mut amb_ctx,
        )
        .await
        .expect_err("ambiguous building must fail with invalid_input");
        assert_eq!(amb_err.exit_code(), EXIT_INVALID_INPUT);
        assert_eq!(amb_err.code(), ErrorCode::InvalidInput);
        assert!(amb_err.message().contains("ID 5"));
        assert!(amb_err.message().contains("ID 7"));
    }

    fn make_plan_courses_fixture() -> Vec<ProgramCompletion> {
        serde_json::from_value(json!([
            {
                "cultivateType": {"id": 1, "code": "01", "nameZh": "主修"},
                "requiredCredits": 40.0,
                "requiredModuleCount": 2,
                "modules": [
                    {
                        "kind": {"id": 10, "code": "04", "nameZh": "限选课"},
                        "requiredCredits": 22.5,
                        "requiredCourseCount": 0,
                        "requiredSubModuleCount": 0,
                        "passedCredits": 18.5,
                        "takingCredits": 14.0,
                        "exemptCredits": 0.0,
                        "status": "failed",
                        "children": [],
                        "courses": [
                            {
                                "courseId": 101,
                                "courseCode": "CS201",
                                "courseNameZh": "算法设计",
                                "credits": 3.0,
                                "courseType": {"id": 10, "code": "04", "nameZh": "限选课"},
                                "isCompulsory": false,
                                "suggestedTerms": [3],
                                "status": "in_progress",
                                "score": null
                            }
                        ]
                    },
                    {
                        "kind": {"id": 11, "code": "05", "nameZh": "通识课"},
                        "requiredCredits": 10.0,
                        "requiredCourseCount": 0,
                        "requiredSubModuleCount": 0,
                        "passedCredits": 10.0,
                        "takingCredits": 0.0,
                        "exemptCredits": 0.0,
                        "status": "passed",
                        "children": [],
                        "courses": [
                            {
                                "courseId": 102,
                                "courseCode": "GE101",
                                "courseNameZh": "中国近现代史纲要",
                                "credits": 3.0,
                                "isCompulsory": true,
                                "suggestedTerms": [1],
                                "status": "passed",
                                "score": "92"
                            }
                        ]
                    }
                ],
                "outOfPlanCourses": [
                    {
                        "courseId": 201,
                        "courseCode": "EX001",
                        "courseNameZh": "创新创业实践",
                        "credits": 2.0,
                        "isCompulsory": false,
                        "suggestedTerms": [],
                        "status": "passed",
                        "score": "优"
                    }
                ]
            }
        ]))
        .expect("valid sample completion")
    }

    #[test]
    fn plan_formats_reassuring_statuses_and_expands_courses_flag() {
        let completions = make_plan_courses_fixture();

        // 1. 默认模块汇总：18.5 + 14.0 >= 22.5 显示 "在修可达标"，不再误报 "未通过"。
        let summary_spec = build_plan_table(&completions, false);
        assert_eq!(summary_spec.rows[0][6], "在修 14 学分（计划外 1 门）");
        assert_eq!(summary_spec.rows[1][6], "在修可达标");
        assert_eq!(summary_spec.rows[2][6], "已修满");

        // 2. --courses 展开全部模块课程与计划外课程。
        let courses_spec = build_plan_table(&completions, true);
        assert_eq!(courses_spec.rows.len(), 3);
        assert_eq!(courses_spec.rows[0][1], "CS201");
        assert_eq!(courses_spec.rows[1][1], "GE101");
        assert_eq!(courses_spec.rows[2][0], "计划外课程");
        assert_eq!(courses_spec.rows[2][1], "EX001");
        assert_eq!(courses_spec.footer.as_deref(), Some("共 3 门课程"));
    }
}

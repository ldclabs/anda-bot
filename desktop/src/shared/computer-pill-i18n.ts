import type { ComputerPillDock } from './computer'

export type ComputerPillLocale = 'en' | 'zh' | 'fr' | 'es' | 'ru' | 'ar'

export interface ComputerPillCopy {
  locale: ComputerPillLocale
  langTag: string
  dir: 'ltr' | 'rtl'
  running: string
  selectWindowTitle: string
  connectingTo: (app: string) => string
  operatingApp: (app: string) => string
  observingLabel: string
  observingApp: (app: string) => string
  executingStep: string
  confirmTitle: string
  confirmExpired: string
  handoffTitle: string
  handoffSubtitle: (app: string) => string
  taskEndedTitle: string
  openAnda: string
  stop: string
  expand: string
  deny: string
  denyAndStop: string
  approveOnce: string
  allow: string
  dragHandle: string
  movedLeft: string
  movedRight: string
  movedUp: string
  movedDown: string
  docked: Record<ComputerPillDock, string>
}

const COPY: Record<ComputerPillLocale, ComputerPillCopy> = {
  en: {
    locale: 'en',
    langTag: 'en',
    dir: 'ltr',
    running: 'Running',
    selectWindowTitle: 'Allow Anda to operate a window?',
    connectingTo: (app) => `Connecting to ${app}`,
    operatingApp: (app) => `Operating ${app}`,
    observingLabel: 'Observing...',
    observingApp: (app) => `Observing ${app}`,
    executingStep: 'Executing step',
    confirmTitle: 'Confirm Computer Use Action',
    confirmExpired: 'Confirmation expired',
    handoffTitle: 'Over to you',
    handoffSubtitle: (app) => `Continue in ${app}`,
    taskEndedTitle: 'Task ended',
    openAnda: 'Open Anda',
    stop: 'Stop task',
    expand: 'Open Anda window',
    deny: 'Deny',
    denyAndStop: 'Deny & Stop',
    approveOnce: 'Approve Once',
    allow: 'Allow',
    dragHandle: 'Move Anda status bar. Drag, use arrow keys, or click to cycle dock position.',
    movedLeft: 'Status bar moved left',
    movedRight: 'Status bar moved right',
    movedUp: 'Status bar moved up',
    movedDown: 'Status bar moved down',
    docked: {
      'top-center': 'Status bar docked top center',
      'top-right': 'Status bar docked top right',
      'top-left': 'Status bar docked top left',
      'bottom-center': 'Status bar docked bottom center'
    }
  },
  zh: {
    locale: 'zh',
    langTag: 'zh-Hans',
    dir: 'ltr',
    running: '正在执行',
    selectWindowTitle: '选择要操作的窗口',
    connectingTo: (app) => `正在连接 ${app}`,
    operatingApp: (app) => `正在操作 ${app}`,
    observingLabel: '正在观察窗口',
    observingApp: (app) => `正在观察 ${app}`,
    executingStep: '正在执行操作',
    confirmTitle: '确认高危操作',
    confirmExpired: '确认已超时',
    handoffTitle: '需要你接手',
    handoffSubtitle: (app) => `请在 ${app} 中继续`,
    taskEndedTitle: '任务已结束',
    openAnda: '展开对话',
    stop: '停止执行',
    expand: '展开 Anda 窗口',
    deny: '拒绝',
    denyAndStop: '拒绝并停止',
    approveOnce: '批准一次',
    allow: '允许',
    dragHandle: '拖动或使用方向键移动 Anda 状态条，单击切换停靠位置',
    movedLeft: '状态条已向左移动',
    movedRight: '状态条已向右移动',
    movedUp: '状态条已向上移动',
    movedDown: '状态条已向下移动',
    docked: {
      'top-center': '状态条已停靠到顶部居中',
      'top-right': '状态条已停靠到右上角',
      'top-left': '状态条已停靠到左上角',
      'bottom-center': '状态条已停靠到底部居中'
    }
  },
  fr: {
    locale: 'fr',
    langTag: 'fr',
    dir: 'ltr',
    running: 'En cours',
    selectWindowTitle: 'Autoriser Anda à contrôler une fenêtre ?',
    connectingTo: (app) => `Connexion à ${app}`,
    operatingApp: (app) => `Action dans ${app}`,
    observingLabel: 'Observation...',
    observingApp: (app) => `Observation de ${app}`,
    executingStep: "Exécution de l'étape",
    confirmTitle: "Confirmer l'action",
    confirmExpired: 'Confirmation expirée',
    handoffTitle: 'À vous de jouer',
    handoffSubtitle: (app) => `Continuer dans ${app}`,
    taskEndedTitle: 'Tâche terminée',
    openAnda: 'Ouvrir Anda',
    stop: 'Arrêter la tâche',
    expand: 'Ouvrir la fenêtre Anda',
    deny: 'Refuser',
    denyAndStop: 'Refuser et arrêter',
    approveOnce: 'Autoriser une fois',
    allow: 'Autoriser',
    dragHandle:
      "Déplacer la barre d'état Anda. Glissez, utilisez les flèches ou cliquez pour changer l'ancrage.",
    movedLeft: "Barre d'état déplacée à gauche",
    movedRight: "Barre d'état déplacée à droite",
    movedUp: "Barre d'état déplacée vers le haut",
    movedDown: "Barre d'état déplacée vers le bas",
    docked: {
      'top-center': "Barre d'état ancrée en haut au centre",
      'top-right': "Barre d'état ancrée en haut à droite",
      'top-left': "Barre d'état ancrée en haut à gauche",
      'bottom-center': "Barre d'état ancrée en bas au centre"
    }
  },
  es: {
    locale: 'es',
    langTag: 'es',
    dir: 'ltr',
    running: 'En ejecución',
    selectWindowTitle: '¿Permitir que Anda opere una ventana?',
    connectingTo: (app) => `Conectando con ${app}`,
    operatingApp: (app) => `Operando en ${app}`,
    observingLabel: 'Observando...',
    observingApp: (app) => `Observando ${app}`,
    executingStep: 'Ejecutando paso',
    confirmTitle: 'Confirmar acción',
    confirmExpired: 'Confirmación vencida',
    handoffTitle: 'Tu turno',
    handoffSubtitle: (app) => `Continúa en ${app}`,
    taskEndedTitle: 'Tarea finalizada',
    openAnda: 'Abrir Anda',
    stop: 'Detener tarea',
    expand: 'Abrir ventana de Anda',
    deny: 'Denegar',
    denyAndStop: 'Denegar y detener',
    approveOnce: 'Aprobar una vez',
    allow: 'Permitir',
    dragHandle:
      'Mover la barra de estado de Anda. Arrastra, usa las flechas o haz clic para cambiar el anclaje.',
    movedLeft: 'Barra de estado movida a la izquierda',
    movedRight: 'Barra de estado movida a la derecha',
    movedUp: 'Barra de estado movida hacia arriba',
    movedDown: 'Barra de estado movida hacia abajo',
    docked: {
      'top-center': 'Barra de estado anclada arriba al centro',
      'top-right': 'Barra de estado anclada arriba a la derecha',
      'top-left': 'Barra de estado anclada arriba a la izquierda',
      'bottom-center': 'Barra de estado anclada abajo al centro'
    }
  },
  ru: {
    locale: 'ru',
    langTag: 'ru',
    dir: 'ltr',
    running: 'Выполняется',
    selectWindowTitle: 'Разрешить Anda управлять окном?',
    connectingTo: (app) => `Подключение к ${app}`,
    operatingApp: (app) => `Работа в ${app}`,
    observingLabel: 'Наблюдение...',
    observingApp: (app) => `Наблюдение за ${app}`,
    executingStep: 'Выполнение шага',
    confirmTitle: 'Подтвердите действие',
    confirmExpired: 'Время подтверждения истекло',
    handoffTitle: 'Ваш ход',
    handoffSubtitle: (app) => `Продолжите в ${app}`,
    taskEndedTitle: 'Задача завершена',
    openAnda: 'Открыть Anda',
    stop: 'Остановить задачу',
    expand: 'Открыть окно Anda',
    deny: 'Отклонить',
    denyAndStop: 'Отклонить и остановить',
    approveOnce: 'Разрешить один раз',
    allow: 'Разрешить',
    dragHandle:
      'Переместить панель состояния Anda. Перетащите, используйте стрелки или нажмите для смены позиции.',
    movedLeft: 'Панель состояния сдвинута влево',
    movedRight: 'Панель состояния сдвинута вправо',
    movedUp: 'Панель состояния сдвинута вверх',
    movedDown: 'Панель состояния сдвинута вниз',
    docked: {
      'top-center': 'Панель состояния закреплена сверху по центру',
      'top-right': 'Панель состояния закреплена сверху справа',
      'top-left': 'Панель состояния закреплена сверху слева',
      'bottom-center': 'Панель состояния закреплена снизу по центру'
    }
  },
  ar: {
    locale: 'ar',
    langTag: 'ar',
    dir: 'rtl',
    running: 'جارٍ التنفيذ',
    selectWindowTitle: 'هل تسمح لـ Anda بالتحكم في نافذة؟',
    connectingTo: (app) => `جارٍ الاتصال بـ ${app}`,
    operatingApp: (app) => `جارٍ العمل في ${app}`,
    observingLabel: 'جارٍ المراقبة...',
    observingApp: (app) => `جارٍ مراقبة ${app}`,
    executingStep: 'جارٍ تنفيذ الخطوة',
    confirmTitle: 'تأكيد الإجراء',
    confirmExpired: 'انتهت مهلة التأكيد',
    handoffTitle: 'دورك الآن',
    handoffSubtitle: (app) => `تابع في ${app}`,
    taskEndedTitle: 'انتهت المهمة',
    openAnda: 'فتح Anda',
    stop: 'إيقاف المهمة',
    expand: 'فتح نافذة Anda',
    deny: 'رفض',
    denyAndStop: 'رفض وإيقاف',
    approveOnce: 'موافقة مرة واحدة',
    allow: 'سماح',
    dragHandle:
      'تحريك شريط حالة Anda. اسحب أو استخدم مفاتيح الأسهم أو انقر لتبديل موضع التثبيت.',
    movedLeft: 'تم تحريك شريط الحالة لليسار',
    movedRight: 'تم تحريك شريط الحالة لليمين',
    movedUp: 'تم تحريك شريط الحالة للأعلى',
    movedDown: 'تم تحريك شريط الحالة للأسفل',
    docked: {
      'top-center': 'تم تثبيت شريط الحالة أعلى الوسط',
      'top-right': 'تم تثبيت شريط الحالة أعلى اليمين',
      'top-left': 'تم تثبيت شريط الحالة أعلى اليسار',
      'bottom-center': 'تم تثبيت شريط الحالة أسفل الوسط'
    }
  }
}

export function computerPillLocale(language: string | undefined): ComputerPillLocale {
  const base = (language || 'en').toLowerCase().split(/[-_]/)[0]
  if (base === 'zh' || base === 'fr' || base === 'es' || base === 'ru' || base === 'ar') {
    return base
  }
  return 'en'
}

export function computerPillCopy(language: string | undefined): ComputerPillCopy {
  return COPY[computerPillLocale(language)]
}
